//! Runs against a PostgreSQL server with `wal_level = logical`
//! (`FLWRS_TEST_POSTGRES`) and MySQL / MariaDB servers with a binary log
//! (`FLWRS_TEST_MYSQL`, `FLWRS_TEST_MARIADB`), each skipped without its
//! variable, with a collecting output.

use super::*;
use crate::configure::out_schema;
use crate::settings::Form;
use flwrs_plugin_kit::sql::Credentials;
use flwrs_plugin_kit::sql::postgres::test_config;
use parking_lot::Mutex;
use serde_json::{Value as Json, json};
use std::sync::Arc;
use std::time::Duration;

/// Collects payloads as JSON; confirms each, or answers `Lost` once
/// `lose_after` were sent.
#[derive(Default)]
struct Collect {
    sent: Mutex<Vec<Json>>,
    lose_after: Option<usize>,
}

impl Output for Collect {
    async fn send(&self, payload: PluginPayload) -> Result<Ticket, SourceError> {
        let mut sent = self.sent.lock();
        let lost = self.lose_after.is_some_and(|n| sent.len() >= n);
        sent.push(flwrs_types::json::to_json(&Value::from_payload(&payload)).unwrap());
        Ok(Box::pin(async move {
            if lost { Err(Unconfirmed::Lost) } else { Ok(()) }
        }))
    }
}

impl Collect {
    /// The first `n` payloads, waiting for them.
    async fn wait(&self, n: usize) -> Vec<Json> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if self.sent.lock().len() >= n {
                return self.sent.lock()[..n].to_vec();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{:?}",
                self.sent.lock()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// A schema with a table `t (id int8, v text)`; the publication and the
/// slot are named like the schema. All dropped by [`Db::drop`].
struct Db {
    pg: Postgres,
    url: String,
    schema: String,
    /// The node's folder.
    dir: tempfile::TempDir,
    /// Drops the slot, publication and schema if the test ends early.
    _cleanup: flwrs_plugin_kit::sql::testing::Cleanup,
}

impl Db {
    async fn new() -> Option<Db> {
        let config = test_config()?.direct().unwrap();
        let pg = Postgres::connect(&config, &Credentials::default())
            .await
            .unwrap();
        let schema = flwrs_plugin_kit::sql::testing::test_name();
        let db = Db {
            pg,
            _cleanup: flwrs_plugin_kit::sql::postgres::drop_later(&config, &schema),
            url: config.url,
            schema,
            dir: tempfile::tempdir().unwrap(),
        };
        db.exec("CREATE SCHEMA $s; CREATE TABLE $s.t (id int8 PRIMARY KEY, v text)")
            .await;
        Some(db)
    }

    async fn exec(&self, sql: &str) {
        let client = self.pg.client().await.unwrap();
        client
            .batch_execute(&sql.replace("$s", &self.schema))
            .await
            .unwrap();
    }

    async fn engine(&self, extra: Json) -> Arc<Engine> {
        let mut args = json!({
            "connection": {"type": "postgres", "url": self.url, "tls": "disable"},
            "publication": self.schema,
            "tables": [format!("{}.t", self.schema)],
            "slot": self.schema,
        });
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        let settings = Form::parse(&args).unwrap().check().unwrap();
        let out = out_schema(&settings).await.unwrap().schema;
        let crate::settings::Server::Postgres(config) = &settings.server else {
            panic!()
        };
        let source = Source::Postgres {
            pg: Postgres::new(config, &Credentials::default()).unwrap(),
            replication: Replication::new(config, &Credentials::default()).unwrap(),
            slot: self.schema.clone(),
            state: self.dir.path().join(STATE_FILE).into(),
        };
        Arc::new(Engine::new(source, settings, out))
    }

    async fn drop(self) {
        cdc::drop_slot(&self.pg, &self.schema, Duration::from_secs(10))
            .await
            .unwrap();
        self.exec("DROP PUBLICATION IF EXISTS $s; DROP SCHEMA $s CASCADE")
            .await;
    }
}

fn spawn(
    engine: &Arc<Engine>,
    out: &Arc<Collect>,
) -> tokio::task::JoinHandle<Result<(), SourceError>> {
    let (engine, out) = (engine.clone(), out.clone());
    tokio::spawn(async move { engine.run(&*out).await })
}

/// The slot is being streamed (so changes made from now on come).
async fn wait_active(db: &Db) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let client = db.pg.client().await.unwrap();
        let active: Option<bool> = client
            .query_opt(
                "SELECT active FROM pg_replication_slots WHERE slot_name = $1",
                &[&db.schema],
            )
            .await
            .unwrap()
            .map(|r| r.get(0));
        if active == Some(true) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the slot isn't streamed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_once_confirmed_are_not_sent_again() {
    let Some(db) = Db::new().await else { return };
    let engine = db.engine(json!({})).await;
    // The first event is confirmed, the second isn't (a lost hub).
    let out = Arc::new(Collect {
        lose_after: Some(1),
        ..Default::default()
    });
    let run = spawn(&engine, &out);
    wait_active(&db).await;
    db.exec("INSERT INTO $s.t VALUES (1, 'a')").await;
    let first = out.wait(1).await;
    assert_eq!(first[0]["op"], "insert");
    assert_eq!(first[0]["table"], "t");
    assert_eq!(first[0]["new"][&db.schema]["t"], json!({"id": 1, "v": "a"}));
    assert_eq!(first[0]["old"], Json::Null);
    assert!(first[0]["lsn"].as_str().unwrap().contains('/'));
    db.exec("UPDATE $s.t SET v = 'b'").await;
    let e = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(e.to_string().contains("wasn't confirmed"), "{e}");
    // A new run: only the unconfirmed update comes again.
    let out = Arc::new(Collect::default());
    let run = spawn(&engine, &out);
    let again = out.wait(1).await;
    assert_eq!(again[0]["op"], "update");
    assert_eq!(again[0]["new"][&db.schema]["t"]["v"], "b");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(out.sent.lock().len(), 1);
    run.abort();
    let _ = run.await;
    db.drop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_operations_asked_for() {
    let Some(db) = Db::new().await else { return };
    db.exec("ALTER TABLE $s.t REPLICA IDENTITY FULL").await;
    let engine = db
        .engine(json!({"operations": ["delete", "truncate"]}))
        .await;
    let out = Arc::new(Collect::default());
    let run = spawn(&engine, &out);
    wait_active(&db).await;
    db.exec("INSERT INTO $s.t VALUES (1, 'a'), (2, 'b')").await;
    db.exec("DELETE FROM $s.t WHERE id = 1").await;
    db.exec("TRUNCATE $s.t").await;
    let events = out.wait(2).await;
    assert_eq!(events[0]["op"], "delete");
    // REPLICA IDENTITY FULL: the whole old row.
    assert_eq!(
        events[0]["old"][&db.schema]["t"],
        json!({"id": 1, "v": "a"})
    );
    assert_eq!(events[1]["op"], "truncate");
    assert_eq!(events[1]["new"], Json::Null);
    run.abort();
    let _ = run.await;
    db.drop().await;
}

/// A MySQL / MariaDB engine on a fresh database with `t (id BIGINT, v
/// TEXT)`, its checkpoint in `dir`.
async fn mysql_engine(
    config: &flwrs_plugin_kit::sql::MysqlConfig,
    dir: &std::path::Path,
    extra: Json,
) -> (Arc<Engine>, Mysql) {
    mysql_engine_on(config, dir, extra, true).await
}

/// [`mysql_engine`]; the table made only with `make` (not on a replica:
/// its own write would be a transaction the primary doesn't have).
async fn mysql_engine_on(
    config: &flwrs_plugin_kit::sql::MysqlConfig,
    dir: &std::path::Path,
    extra: Json,
    make: bool,
) -> (Arc<Engine>, Mysql) {
    let my = Mysql::connect(config, &Credentials::default())
        .await
        .unwrap();
    if make {
        my.execute(
            "CREATE TABLE IF NOT EXISTS t (id BIGINT PRIMARY KEY, v TEXT)",
            vec![],
        )
        .await
        .unwrap();
    }
    let mut args = json!({
        "connection": config.test_json(),
        "tables": ["t"],
    });
    for (k, v) in extra.as_object().unwrap() {
        args[k] = v.clone();
    }
    let settings = Form::parse(&args).unwrap().check().unwrap();
    let out = out_schema(&settings).await.unwrap().schema;
    let source = Source::Mysql {
        // As the plugin: the stream on the server itself.
        my: Mysql::new(&config.direct().unwrap(), &Credentials::default()).unwrap(),
        server_id: 200_000 + (std::process::id() % 100_000),
        state: dir.join(STATE_FILE).into(),
    };
    (Arc::new(Engine::new(source, settings, out)), my)
}

/// The run saved where it starts (so changes made from now on come).
async fn wait_saved(dir: &std::path::Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !dir.join(STATE_FILE).exists() {
        assert!(tokio::time::Instant::now() < deadline, "no position saved");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_once_confirmed_are_not_sent_again_in_mysql() {
    for (server, config, _drop) in flwrs_plugin_kit::sql::mysql::test_configs().await {
        let dir = tempfile::tempdir().unwrap();
        let (engine, my) = mysql_engine(&config, dir.path(), json!({})).await;
        let db = my.db_name().unwrap().to_string();
        let out = Arc::new(Collect {
            lose_after: Some(1),
            ..Default::default()
        });
        let run = spawn(&engine, &out);
        wait_saved(dir.path()).await;
        my.execute("INSERT INTO t VALUES (1, 'a')", vec![])
            .await
            .unwrap();
        let first = out.wait(1).await;
        assert_eq!(first[0]["op"], "insert", "{server}");
        assert_eq!(first[0]["schema"], db.as_str());
        assert_eq!(first[0]["new"][&db]["t"], json!({"id": 1, "v": "a"}));
        assert!(first[0]["lsn"].as_str().unwrap().contains(':'));
        assert!(first[0]["xid"].as_u64().unwrap() > 0, "{server}");
        my.execute("UPDATE t SET v = 'b'", vec![]).await.unwrap();
        let e = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(e.to_string().contains("wasn't confirmed"), "{server}: {e}");
        // A new run (a new engine, as after a restart): only the
        // unconfirmed update comes again.
        let (engine, _) = mysql_engine(&config, dir.path(), json!({})).await;
        let out = Arc::new(Collect::default());
        let run = spawn(&engine, &out);
        let again = out.wait(1).await;
        assert_eq!(again[0]["op"], "update", "{server}");
        assert_eq!(again[0]["old"][&db]["t"]["v"], "a");
        assert_eq!(again[0]["new"][&db]["t"]["v"], "b");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(out.sent.lock().len(), 1, "{server}");
        run.abort();
        let _ = run.await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_operations_asked_for_in_mysql() {
    for (server, config, _drop) in flwrs_plugin_kit::sql::mysql::test_configs().await {
        let dir = tempfile::tempdir().unwrap();
        let (engine, my) = mysql_engine(
            &config,
            dir.path(),
            json!({"operations": ["delete", "truncate"]}),
        )
        .await;
        let db = my.db_name().unwrap().to_string();
        let out = Arc::new(Collect::default());
        let run = spawn(&engine, &out);
        wait_saved(dir.path()).await;
        for sql in [
            "INSERT INTO t VALUES (1, 'a'), (2, 'b')",
            "DELETE FROM t WHERE id = 1",
            "TRUNCATE TABLE t",
        ] {
            my.execute(sql, vec![]).await.unwrap();
        }
        let events = out.wait(2).await;
        assert_eq!(events[0]["op"], "delete", "{server}");
        assert_eq!(events[0]["old"][&db]["t"], json!({"id": 1, "v": "a"}));
        assert_eq!(events[1]["op"], "truncate", "{server}");
        assert_eq!(events[1]["new"], Json::Null);
        run.abort();
        let _ = run.await;
    }
}

/// Rows 1 to 5 sent with op snapshot, two at a time; a run that loses the
/// hub after three goes on after the last chunk confirmed (rows 3 to 5),
/// then the stream follows.
async fn check_snapshot(
    label: &str,
    engine: impl Fn() -> std::pin::Pin<Box<dyn Future<Output = Arc<Engine>> + Send>>,
    insert: impl Fn() -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>>,
    table: impl Fn(&Json) -> Json,
) {
    let out = Arc::new(Collect {
        lose_after: Some(2),
        ..Default::default()
    });
    let run = spawn(&engine().await, &out);
    let e = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(e.to_string().contains("wasn't confirmed"), "{label}: {e}");
    let first = out.wait(3).await;
    assert_eq!(first[0]["op"], "snapshot", "{label}");
    assert_eq!(table(&first[0]), json!({"id": 1, "v": "a1"}), "{label}");
    assert_eq!(first[0]["old"], Json::Null);
    let out = Arc::new(Collect::default());
    let run = spawn(&engine().await, &out);
    let rest = out.wait(3).await;
    let ids: Vec<Json> = rest.iter().map(|e| table(e)["id"].clone()).collect();
    assert_eq!(ids, [json!(3), json!(4), json!(5)], "{label}");
    assert!(rest.iter().all(|e| e["op"] == "snapshot"));
    insert().await;
    let all = out.wait(4).await;
    assert_eq!(all[3]["op"], "insert", "{label}");
    assert_eq!(table(&all[3])["id"], 6);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(out.sent.lock().len(), 4, "{label}");
    run.abort();
    let _ = run.await;
    // Read once: a new run only streams (the insert may come again: the
    // aborted run may not have recorded its confirmation yet).
    let out = Arc::new(Collect::default());
    let run = spawn(&engine().await, &out);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        out.sent.lock().iter().all(|e| e["op"] == "insert"),
        "{label}: {:?}",
        out.sent.lock()
    );
    run.abort();
    let _ = run.await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_comes_first_and_goes_on_after_a_restart() {
    let Some(db) = Db::new().await else { return };
    db.exec("INSERT INTO $s.t SELECT i, 'a' || i FROM generate_series(1, 5) i")
        .await;
    let db = Arc::new(db);
    let schema = db.schema.clone();
    let (d1, d2) = (db.clone(), db.clone());
    check_snapshot(
        "postgres",
        move || {
            let db = d1.clone();
            Box::pin(async move {
                db.engine(json!({"snapshot": true, "snapshot_chunk": 2}))
                    .await
            })
        },
        move || {
            let db = d2.clone();
            Box::pin(async move { db.exec("INSERT INTO $s.t VALUES (6, 'a6')").await })
        },
        move |e| e["new"][&schema]["t"].clone(),
    )
    .await;
    Arc::into_inner(db).unwrap().drop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_comes_first_and_goes_on_after_a_restart_in_mysql() {
    for (server, config, _drop) in flwrs_plugin_kit::sql::mysql::test_configs().await {
        let dir = tempfile::tempdir().unwrap();
        let (_, my) = mysql_engine(&config, dir.path(), json!({})).await;
        for i in 1..=5 {
            my.execute(&format!("INSERT INTO t VALUES ({i}, 'a{i}')"), vec![])
                .await
                .unwrap();
        }
        let db = my.db_name().unwrap().to_string();
        let my = Arc::new(my);
        let path = dir.path().to_path_buf();
        check_snapshot(
            &server,
            move || {
                let (config, path) = (config.clone(), path.clone());
                Box::pin(async move {
                    mysql_engine(
                        &config,
                        &path,
                        json!({"snapshot": true, "snapshot_chunk": 2}),
                    )
                    .await
                    .0
                })
            },
            move || {
                let my = my.clone();
                Box::pin(async move {
                    my.execute("INSERT INTO t VALUES (6, 'a6')", vec![])
                        .await
                        .unwrap();
                })
            },
            move |e| e["new"][&db]["t"].clone(),
        )
        .await;
    }
}

/// A node whose checkpoint has GTIDs goes on on a replica holding the same
/// transactions (a failover): only what it hadn't handed on comes
/// (`FLWRS_TEST_MYSQL_REPLICA` / `FLWRS_TEST_MARIADB_REPLICA`: a replica of
/// the server, by GTID, without a database in the URL).
#[tokio::test(flavor = "multi_thread")]
async fn follows_gtids_to_a_replica() {
    for (server, config, _drop) in flwrs_plugin_kit::sql::mysql::test_configs().await {
        let Ok(replica) = std::env::var(format!("{server}_REPLICA")) else {
            continue;
        };
        let dir = tempfile::tempdir().unwrap();
        let (engine, my) = mysql_engine(&config, dir.path(), json!({})).await;
        let db = my.db_name().unwrap().to_string();
        let out = Arc::new(Collect {
            lose_after: Some(1),
            ..Default::default()
        });
        let run = spawn(&engine, &out);
        wait_saved(dir.path()).await;
        my.execute("INSERT INTO t VALUES (1, 'a')", vec![])
            .await
            .unwrap();
        assert_eq!(out.wait(1).await[0]["op"], "insert", "{server}");
        my.execute("UPDATE t SET v = 'b'", vec![]).await.unwrap();
        let e = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(e.to_string().contains("wasn't confirmed"), "{server}: {e}");
        let saved: Json =
            serde_json::from_slice(&std::fs::read(dir.path().join(STATE_FILE)).unwrap()).unwrap();
        assert!(saved["gtid"].is_string(), "{server}: {saved}");
        // The replica (with the update) takes over.
        let mut url = url::Url::parse(&replica).unwrap();
        url.set_path(&format!("/{db}"));
        let replica = flwrs_plugin_kit::sql::MysqlConfig {
            url: url.to_string(),
            ..config.clone()
        };
        let mine = Mysql::connect(&replica, &Credentials::default())
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let rows = mine
                .query("SELECT CAST(v AS CHAR) FROM t WHERE id = 1", vec![], &[])
                .await
                .unwrap_or_default();
            if rows.first().and_then(|r| r.first()) == Some(&Value::String("b".into())) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{server}: not replicated"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (engine, _) = mysql_engine_on(&replica, dir.path(), json!({}), false).await;
        let out = Arc::new(Collect::default());
        let run = spawn(&engine, &out);
        let again = out.wait(1).await;
        assert_eq!(again[0]["op"], "update", "{server}: {again:?}");
        assert_eq!(again[0]["new"][&db]["t"]["v"], "b");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(out.sent.lock().len(), 1, "{server}: {:?}", out.sent.lock());
        run.abort();
        let _ = run.await;
    }
}
