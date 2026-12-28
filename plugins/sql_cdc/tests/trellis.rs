//! The SQL changes source checked with trellis against a PostgreSQL server
//! with `wal_level = logical`, and MySQL / MariaDB servers with a binary
//! log: the protocol audit, the behaviour tests and the configurator's tests
//! in `tests/trellis/`, against the binaries cargo built for this test. They
//! run when `FLWRS_TEST_POSTGRES` (`FLWRS_TEST_MYSQL`, `FLWRS_TEST_MARIADB`)
//! names a server (a URL), and are skipped otherwise. Each PostgreSQL test
//! has a schema, publication and slot of its own, each MySQL one a
//! database, named after it (the configurator's snapshot holds the name),
//! made afresh and dropped afterwards.

use flwrs_plugin_kit::sql::Credentials;
use flwrs_plugin_kit::sql::postgres::cdc::drop_slot;
use flwrs_plugin_kit::sql::postgres::{Postgres, test_config};
use flwrs_trellis::stimulus::{Stimulus, StimulusCtx};
use flwrs_trellis::{Audit, Outcome, Target, Tester};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-sql-cdc"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-sql-cdc-config"))
}

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis")
}

/// `name`: the schema (a table `t (id int8, v text)`), the publication and
/// the slot.
struct Db {
    pg: Arc<Postgres>,
    url: String,
    name: String,
    /// Drops the slot, publication and schema if the test ends early.
    _cleanup: flwrs_plugin_kit::sql::testing::Cleanup,
}

impl Db {
    async fn new(name: &str) -> Option<Db> {
        // (The test files name no pooler.)
        let Some(config) = test_config().and_then(|c| c.direct()) else {
            eprintln!("FLWRS_TEST_POSTGRES isn't set: skipped");
            return None;
        };
        let pg = Postgres::connect(&config, &Credentials::default())
            .await
            .unwrap();
        let db = Db {
            pg: Arc::new(pg),
            _cleanup: flwrs_plugin_kit::sql::postgres::drop_later(&config, name),
            url: config.url,
            name: name.into(),
        };
        db.clean().await;
        db.exec("CREATE SCHEMA $s; CREATE TABLE $s.t (id int8 PRIMARY KEY, v text)")
            .await;
        Some(db)
    }

    async fn exec(&self, sql: &str) {
        let client = self.pg.client().await.unwrap();
        client
            .batch_execute(&sql.replace("$s", &self.name))
            .await
            .unwrap();
    }

    /// What an earlier run may have left.
    async fn clean(&self) {
        drop_slot(&self.pg, &self.name, Duration::from_secs(10))
            .await
            .unwrap();
        self.exec("DROP PUBLICATION IF EXISTS $s; DROP SCHEMA IF EXISTS $s CASCADE")
            .await;
    }

    /// Inserts rows 1, 2, … one per call, once the plugin streams its slot
    /// (changes before the slot exists aren't kept).
    fn inserter(&self) -> impl Stimulus + 'static {
        let n = Arc::new(AtomicU32::new(0));
        let (pg, name) = (self.pg.clone(), self.name.clone());
        move |_: StimulusCtx| {
            let n = n.fetch_add(1, Ordering::SeqCst) + 1;
            let (pg, name) = (pg.clone(), name.clone());
            Box::pin(async move {
                let client = pg.client().await.map_err(|e| e.message)?;
                for _ in 0..500 {
                    let row = client
                        .query_opt(
                            "SELECT active FROM pg_replication_slots WHERE slot_name = $1",
                            &[&name],
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                    if row.is_some_and(|r| r.get::<_, bool>(0)) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                client
                    .batch_execute(&format!("INSERT INTO {name}.t VALUES ({n}, 'v{n}')"))
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(None)
            })
        }
    }

    fn launch_args(&self, file: &str) -> serde_json::Value {
        let text = std::fs::read_to_string(dir().join(file))
            .unwrap()
            .replace("${pg}", &self.url);
        serde_json::from_str(&text).unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol() {
    let Some(db) = Db::new("trellis_cdc_audit").await else {
        return;
    };
    let target = target()
        .with_launch_args(db.launch_args("audit.json"))
        .unwrap();
    let results = Audit::new(target).stimulus(db.inserter()).run().await;
    db.clean().await;
    assert!(
        results.iter().all(|r| r.outcome == Outcome::Pass),
        "{}",
        flwrs_trellis::report(&results)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn behaves() {
    let Some(db) = Db::new("trellis_cdc").await else {
        return;
    };
    let mut results = vec![];
    for file in [
        "changes.test.toml",
        "changes.configure.toml",
        "no_publication.configure.toml",
    ] {
        let mut tester = Tester::new(target())
            .var("pg", &db.url)
            .update(std::env::var_os("FLWRS_UPDATE").is_some())
            .stimulus(db.inserter());
        results.push(tester.run_file(&dir().join(file)).await);
    }
    db.clean().await;
    for result in results {
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{}",
            flwrs_trellis::testing::report(std::slice::from_ref(&result))
        );
    }
}

/// MySQL / MariaDB (`FLWRS_TEST_MYSQL`, `FLWRS_TEST_MARIADB`; none
/// without them): a database `name` on each server (made afresh, dropped
/// with the third, also when the test fails) with `t (id BIGINT, v TEXT)`, as (server, its URL).
async fn mysql(name: &str) -> Vec<(String, String, flwrs_plugin_kit::sql::testing::Cleanup)> {
    use flwrs_plugin_kit::sql::mysql::mysql_async::prelude::Queryable;
    use flwrs_plugin_kit::sql::mysql::mysql_async::{Conn, Opts};
    let mut out = vec![];
    for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
        let Ok(base) = std::env::var(format!("{var}_DIRECT")).or_else(|_| std::env::var(var))
        else {
            continue;
        };
        let mut conn = Conn::new(Opts::from_url(&base).unwrap()).await.unwrap();
        for sql in [
            format!("DROP DATABASE IF EXISTS {name}"),
            format!("CREATE DATABASE {name}"),
            format!("CREATE TABLE {name}.t (id BIGINT PRIMARY KEY, v TEXT)"),
        ] {
            conn.query_drop(sql).await.unwrap();
        }
        let _ = conn.disconnect().await;
        let mut url = url::Url::parse(&base).unwrap();
        url.set_path(&format!("/{name}"));
        let cleanup = flwrs_plugin_kit::sql::mysql::drop_later(&base, name);
        out.push((var.to_string(), url.to_string(), cleanup));
    }
    out
}

async fn drop_mysql(url: &str) {
    use flwrs_plugin_kit::sql::mysql::mysql_async::prelude::Queryable;
    use flwrs_plugin_kit::sql::mysql::mysql_async::{Conn, Opts};
    let opts = Opts::from_url(url).unwrap();
    let name = opts.db_name().unwrap().to_string();
    let mut conn = Conn::new(opts).await.unwrap();
    conn.query_drop(format!("DROP DATABASE IF EXISTS {name}"))
        .await
        .unwrap();
    let _ = conn.disconnect().await;
}

/// Inserts rows 1, 2, … one per call into `t`, once the plugin reads the
/// binary log (it starts at the log's end: changes before aren't sent).
fn mysql_inserter(url: &str) -> impl Stimulus + 'static {
    use flwrs_plugin_kit::sql::mysql::mysql_async::prelude::Queryable;
    use flwrs_plugin_kit::sql::mysql::mysql_async::{Conn, Opts};
    let n = Arc::new(AtomicU32::new(0));
    let opts = Opts::from_url(url).unwrap();
    move |_: StimulusCtx| {
        let n = n.fetch_add(1, Ordering::SeqCst) + 1;
        let opts = opts.clone();
        Box::pin(async move {
            let db = opts.db_name().unwrap().to_string();
            let mut conn = Conn::new(opts).await.map_err(|e| e.to_string())?;
            for _ in 0..500 {
                let dumps: Option<u64> = conn
                    .exec_first(
                        "SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE COMMAND LIKE 'Binlog Dump%' AND DB = ?",
                        (&db,),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                if dumps.unwrap_or(0) > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            conn.query_drop(format!("INSERT INTO t VALUES ({n}, 'v{n}')"))
                .await
                .map_err(|e| e.to_string())?;
            let _ = conn.disconnect().await;
            Ok(None)
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol_with_mysql() {
    for (server, url, _drop) in mysql("trellis_cdc_audit").await {
        let text = std::fs::read_to_string(dir().join("mysql_audit.json"))
            .unwrap()
            .replace("${mysql}", &url);
        let target = target()
            .with_launch_args(serde_json::from_str(&text).unwrap())
            .unwrap();
        let results = Audit::new(target)
            .stimulus(mysql_inserter(&url))
            .run()
            .await;
        drop_mysql(&url).await;
        assert!(
            results.iter().all(|r| r.outcome == Outcome::Pass),
            "{server}: {}",
            flwrs_trellis::report(&results)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn behaves_with_mysql() {
    for (server, url, _drop) in mysql("trellis_cdc").await {
        let mut results = vec![];
        for file in [
            "mysql_changes.test.toml",
            "mysql_changes.configure.toml",
            "mysql_no_table.configure.toml",
        ] {
            let mut tester = Tester::new(target())
                .var("mysql", &url)
                .update(std::env::var_os("FLWRS_UPDATE").is_some())
                .stimulus(mysql_inserter(&url));
            results.push(tester.run_file(&dir().join(file)).await);
        }
        drop_mysql(&url).await;
        for result in results {
            assert_eq!(
                result.outcome,
                Outcome::Pass,
                "{server}: {}",
                flwrs_trellis::testing::report(std::slice::from_ref(&result))
            );
        }
    }
}

/// mysql_changes.json on `url` (a replica id of its own: two replicas
/// with one id would knock each other off), its position kept by `state`.
fn mysql_with_state(url: &str, state: serde_json::Value) -> Target {
    let text = std::fs::read_to_string(dir().join("mysql_changes.json"))
        .unwrap()
        .replace("${mysql}", url);
    let mut args: serde_json::Value = serde_json::from_str(&text).unwrap();
    args["server_id"] = serde_json::json!(4012);
    args["state"] = state;
    target().with_launch_args(args).unwrap()
}

/// Inserts rows 1, 2, … one per call into `t`, once a replica connection
/// newer than the one the previous call saw reads the binary log (each
/// call here follows a restart; a killed plugin's connection may linger on
/// the server, and a stimulus going by it would insert before the new one
/// streams). It waits in the background: the fake hub answers the plugin's
/// state requests only while the test reads its connection, and the
/// plugin streams only once it has its position.
fn fresh_dump_inserter(url: &str, newest_before: u64) -> impl Stimulus + 'static {
    use flwrs_plugin_kit::sql::mysql::mysql_async::prelude::Queryable;
    use flwrs_plugin_kit::sql::mysql::mysql_async::{Conn, Opts};
    let n = Arc::new(AtomicU32::new(0));
    let seen = Arc::new(std::sync::atomic::AtomicU64::new(newest_before));
    let opts = Opts::from_url(url).unwrap();
    move |_: StimulusCtx| {
        let n = n.fetch_add(1, Ordering::SeqCst) + 1;
        let seen = seen.clone();
        let opts = opts.clone();
        tokio::spawn(async move {
            let db = opts.db_name().unwrap().to_string();
            let mut conn = Conn::new(opts).await.unwrap();
            for _ in 0..1000 {
                let id: Option<Option<u64>> = conn
                    .exec_first(
                        "SELECT MAX(ID) FROM information_schema.PROCESSLIST WHERE COMMAND LIKE 'Binlog Dump%' AND DB = ?",
                        (&db,),
                    )
                    .await
                    .unwrap();
                let newest = id.flatten().unwrap_or(0);
                if newest > seen.load(Ordering::SeqCst) {
                    seen.store(newest, Ordering::SeqCst);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            conn.query_drop(format!("INSERT INTO t VALUES ({n}, 'v{n}')"))
                .await
                .unwrap();
            let _ = conn.disconnect().await;
        });
        Box::pin(async { Ok(None) })
    }
}

/// The newest replica connection reading the binary log for `url`'s
/// database (0: none).
async fn newest_dump(url: &str) -> u64 {
    use flwrs_plugin_kit::sql::mysql::mysql_async::prelude::Queryable;
    use flwrs_plugin_kit::sql::mysql::mysql_async::{Conn, Opts};
    let opts = Opts::from_url(url).unwrap();
    let db = opts.db_name().unwrap().to_string();
    let mut conn = Conn::new(opts).await.unwrap();
    let id: Option<Option<u64>> = conn
        .exec_first(
            "SELECT MAX(ID) FROM information_schema.PROCESSLIST WHERE COMMAND LIKE 'Binlog Dump%' AND DB = ?",
            (&db,),
        )
        .await
        .unwrap();
    let _ = conn.disconnect().await;
    id.flatten().unwrap_or(0)
}

async fn run_node(target: Target, url: &str, file: &str, server: &str) {
    let before = newest_dump(url).await;
    let mut tester = Tester::new(target).stimulus(fresh_dump_inserter(url, before));
    let result = tester.run_file(&dir().join(file)).await;
    assert_eq!(
        result.outcome,
        Outcome::Pass,
        "{server}: {}",
        flwrs_trellis::testing::report(std::slice::from_ref(&result))
    );
}

/// The position kept by the server, then in the node's own tables (a
/// database on the same server), from which a node started in a fresh
/// folder goes on.
#[tokio::test(flavor = "multi_thread")]
async fn keeps_its_position_on_the_server_or_in_a_database() {
    use flwrs_plugin_kit::sql::mysql::mysql_async::prelude::Queryable;
    use flwrs_plugin_kit::sql::mysql::mysql_async::{Conn, Opts};
    use flwrs_plugin_kit::sql::testing::test_name;
    for (server, url, _drop) in mysql("trellis_cdc_node").await {
        let target = mysql_with_state(&url, serde_json::json!({"backend": "server"}));
        run_node(target, &url, "node_changes.test.toml", &server).await;
        drop_mysql(&url).await;
    }
    for (server, url, _drop) in mysql("trellis_cdc_node").await {
        let base = std::env::var(&server).unwrap();
        let schema = test_name();
        let _cleanup = flwrs_plugin_kit::sql::mysql::drop_later(&base, &schema);
        let state = serde_json::json!({"backend": "database", "database": {
            "connection": {"type": "mysql", "url": base, "tls": "disable"},
            "schema": schema, "name": "cdc"}});
        run_node(
            mysql_with_state(&url, state.clone()),
            &url,
            "node_changes.test.toml",
            &server,
        )
        .await;
        let mut conn = Conn::new(Opts::from_url(&url).unwrap()).await.unwrap();
        conn.query_drop("INSERT INTO t VALUES (4, 'v4')")
            .await
            .unwrap();
        let _ = conn.disconnect().await;
        run_node(
            mysql_with_state(&url, state),
            &url,
            "node_moved.test.toml",
            &server,
        )
        .await;
        drop_mysql(&url).await;
    }
}
