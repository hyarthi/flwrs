//! Runs against a PostgreSQL server (`FLWRS_TEST_POSTGRES`), MySQL and
//! MariaDB servers (`FLWRS_TEST_MYSQL`, `FLWRS_TEST_MARIADB`; each skipped
//! without its variable) and a SQLite file, with a collecting output.

use super::*;
use crate::configure::out_schema;
use crate::settings::Form;
use flwrs_plugin_kit::sql::Credentials;
use flwrs_plugin_kit::sql::postgres::{Postgres, test_config};
use parking_lot::Mutex;
use serde_json::json;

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
    fn take(&self) -> Vec<Json> {
        std::mem::take(&mut *self.sent.lock())
    }
}

/// A table `t (id, v)` of its own: in a Postgres schema of its own
/// (dropped after), or in a fresh SQLite file. `$s.` in SQL names where
/// it is.
struct Db {
    db: Database,
    connection: Json,
    /// Postgres: the schema.
    schema: Option<String>,
    _dir: Option<tempfile::TempDir>,
    /// Drops what the test made on a server when it ends.
    _cleanup: flwrs_plugin_kit::sql::testing::Cleanup,
}

impl Db {
    async fn new() -> Option<Db> {
        let config = test_config()?;
        let db = Database::Postgres(
            Postgres::connect(&config, &Credentials::default())
                .await
                .unwrap(),
        );
        let schema = flwrs_plugin_kit::sql::testing::test_name();
        exec(&db, &format!("CREATE SCHEMA {schema}")).await;
        exec(
            &db,
            &format!("CREATE TABLE {schema}.t (id int8 PRIMARY KEY, v text)"),
        )
        .await;
        Some(Db {
            db,
            _cleanup: flwrs_plugin_kit::sql::postgres::drop_later(&config, &schema),
            connection: json!({"type": "postgres", "url": config.url, "tls": "disable"}),
            schema: Some(schema),
            _dir: None,
        })
    }

    fn sqlite() -> Db {
        let dir = tempfile::tempdir().unwrap();
        let config = flwrs_plugin_kit::sql::sqlite::test_database(
            dir.path(),
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)",
        );
        Db {
            db: Database::Sqlite(flwrs_plugin_kit::sql::sqlite::Sqlite::new(&config)),
            connection: json!({"type": "sqlite", "path": config.path}),
            schema: None,
            _dir: Some(dir),
            _cleanup: Default::default(),
        }
    }

    /// A fresh database on each MySQL / MariaDB server named.
    async fn mysql() -> Vec<Db> {
        let mut out = vec![];
        for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
            let Ok(url) = std::env::var(var) else {
                continue;
            };
            // Each its own clean-up: they outlive this loop.
            let (config, cleanup) = flwrs_plugin_kit::sql::mysql::test_database(&url).await;
            let db = Database::new(
                &flwrs_plugin_kit::sql::ConnectionConfig::Mysql(config.clone()),
                &Credentials::default(),
            )
            .unwrap();
            exec(&db, "CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)").await;
            out.push(Db {
                db,
                connection: json!({"type": "mysql", "url": config.url, "tls": "disable"}),
                schema: None,
                _dir: None,
                _cleanup: cleanup,
            });
        }
        out
    }

    fn here(&self, sql: &str) -> String {
        match &self.schema {
            Some(schema) => sql.replace("$s", schema),
            None => sql.replace("$s.", ""),
        }
    }

    async fn exec(&self, sql: &str) {
        exec(&self.db, &self.here(sql)).await;
    }

    async fn engine(&self, dir: &std::path::Path, extra: Json) -> Engine {
        let mut args = json!({ "connection": self.connection });
        for (k, v) in extra.as_object().unwrap() {
            let v = match v {
                Json::String(s) => Json::String(self.here(s)),
                v => v.clone(),
            };
            args[k] = v;
        }
        let settings = Form::parse(&args).unwrap().check().unwrap();
        let (out, _) = out_schema(&settings).await.unwrap();
        let (state, _) = State::open(&dir.join(crate::state::FILE), "basis").unwrap();
        let db = Database::new(&settings.connection.connection, &Credentials::default()).unwrap();
        Engine::new(db, settings, out, state)
    }

    async fn drop(self) {
        if let Some(schema) = &self.schema {
            exec(&self.db, &format!("DROP SCHEMA {schema} CASCADE")).await;
        }
    }
}

async fn exec(db: &Database, sql: &str) {
    for statement in sql.split("; ") {
        let d = db.describe_sql(statement).await.unwrap();
        db.execute(&d.sql, vec![]).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn new_rows_past_the_cursor_across_restarts() {
    let Some(db) = Db::new().await else { return };
    new_rows(db).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn new_rows_past_the_cursor_across_restarts_in_sqlite() {
    new_rows(Db::sqlite()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn new_rows_past_the_cursor_across_restarts_in_mysql() {
    for db in Db::mysql().await {
        new_rows(db).await;
    }
}

async fn new_rows(db: Db) {
    let dir = tempfile::tempdir().unwrap();
    let settings = json!({
        "query": "SELECT id, v FROM $s.t WHERE id > :@cursor ORDER BY id LIMIT 2",
        "emit": "new", "cursor": "id", "cursor_start": 0,
    });
    db.exec("INSERT INTO $s.t VALUES (1, 'a'), (2, 'b'), (3, 'c')")
        .await;
    let engine = db.engine(dir.path(), settings.clone()).await;
    let out = Collect::default();
    // Pages of two until none are left.
    engine.catch_up(&out).await.unwrap();
    assert_eq!(
        out.take(),
        [
            json!({"id": 1, "v": "a"}),
            json!({"id": 2, "v": "b"}),
            json!({"id": 3, "v": "c"})
        ]
    );
    engine.catch_up(&out).await.unwrap();
    assert!(out.take().is_empty());
    // A lost connection after one more: what was confirmed is kept.
    db.exec("INSERT INTO $s.t VALUES (4, 'd'), (5, 'e')").await;
    let losing = Collect {
        lose_after: Some(1),
        ..Default::default()
    };
    assert!(engine.pass(&losing).await.is_err());
    drop(engine);
    let engine = db.engine(dir.path(), settings).await;
    engine.catch_up(&out).await.unwrap();
    assert_eq!(out.take(), [json!({"id": 5, "v": "e"})]);
    db.drop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_rows_only() {
    let Some(db) = Db::new().await else { return };
    changed_rows(db).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_rows_only_in_sqlite() {
    changed_rows(Db::sqlite()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_rows_only_in_mysql() {
    for db in Db::mysql().await {
        changed_rows(db).await;
    }
}

async fn changed_rows(db: Db) {
    let dir = tempfile::tempdir().unwrap();
    db.exec("INSERT INTO $s.t VALUES (1, 'a'), (2, 'b')").await;
    let engine = db
        .engine(
            dir.path(),
            json!({"query": "SELECT id, v FROM $s.t", "emit": "changes", "key": ["id"]}),
        )
        .await;
    let out = Collect::default();
    engine.pass(&out).await.unwrap();
    assert_eq!(out.take().len(), 2);
    engine.pass(&out).await.unwrap();
    assert!(out.take().is_empty());
    db.exec("UPDATE $s.t SET v = 'B' WHERE id = 2; INSERT INTO $s.t VALUES (3, 'c')")
        .await;
    engine.pass(&out).await.unwrap();
    assert_eq!(
        out.take(),
        [json!({"id": 2, "v": "B"}), json!({"id": 3, "v": "c"})]
    );
    db.drop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn runs_on_notifications() {
    let Some(db) = Db::new().await else { return };
    let dir = tempfile::tempdir().unwrap();
    let channel = db.schema.clone().unwrap();
    let engine = db
        .engine(
            dir.path(),
            json!({
                "query": "SELECT id, v FROM $s.t WHERE id > :@cursor ORDER BY id",
                "emit": "new", "cursor": "id", "cursor_start": 0,
                "trigger": "listen", "channels": [channel],
            }),
        )
        .await;
    let out = Collect::default();
    let wait_for = |n: usize| {
        let out = &out;
        async move {
            let deadline = Instant::now() + Duration::from_secs(10);
            while out.sent.lock().len() < n {
                assert!(Instant::now() < deadline, "{:?}", out.sent.lock());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    db.exec("INSERT INTO $s.t VALUES (1, 'a')").await;
    let checks = async {
        // The first run comes at the start.
        wait_for(1).await;
        db.exec(&format!(
            "INSERT INTO $s.t VALUES (2, 'b'); NOTIFY \"{channel}\""
        ))
        .await;
        wait_for(2).await;
    };
    tokio::select! {
        r = engine.run(&out) => panic!("stopped: {r:?}"),
        _ = checks => {}
    }
    assert_eq!(
        out.take(),
        [json!({"id": 1, "v": "a"}), json!({"id": 2, "v": "b"})]
    );
    db.drop().await;
}

/// Two hosts, each holding half of the slots: each row is emitted by one of
/// them, once, and each keeps its own slots' progress.
#[tokio::test(flavor = "multi_thread")]
async fn rows_split_by_slot_in_sqlite() {
    use flwrs_plugin::plugin::partition::KeyPath;
    use flwrs_plugin::plugin::slots::{Held, Slots};
    let db = Db::sqlite();
    let values: Vec<String> = (1..=40).map(|i| format!("({i}, 'v{i}')")).collect();
    db.exec(&format!("INSERT INTO $s.t VALUES {}", values.join(", ")))
        .await;
    let settings = json!({
        "query": "SELECT id, v FROM $s.t WHERE id > :@cursor ORDER BY id LIMIT 7",
        "emit": "new", "cursor": "id", "cursor_start": 0,
    });
    let host = |slots: std::ops::Range<u32>| {
        let s = Slots::new();
        s.hold_for_tests(Held {
            enabled: true,
            slots: 4,
            epochs: slots.map(|slot| (slot, 1)).collect(),
            key: std::sync::Arc::new(vec![KeyPath::parse("id").unwrap()]),
            ..Default::default()
        });
        s
    };
    let (a_dir, b_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = db
        .engine(a_dir.path(), settings.clone())
        .await
        .with_slots(host(0..2));
    let b = db
        .engine(b_dir.path(), settings.clone())
        .await
        .with_slots(host(2..4));
    let (out_a, out_b) = (Collect::default(), Collect::default());
    a.catch_up(&out_a).await.unwrap();
    b.catch_up(&out_b).await.unwrap();
    let ids =
        |rows: Vec<Json>| -> Vec<i64> { rows.iter().map(|r| r["id"].as_i64().unwrap()).collect() };
    let (ids_a, ids_b) = (ids(out_a.take()), ids(out_b.take()));
    // An integer key is its own hash: the slot is id % 4.
    assert!(ids_a.iter().all(|id| id % 4 < 2), "{ids_a:?}");
    assert!(ids_b.iter().all(|id| id % 4 >= 2), "{ids_b:?}");
    let mut all: Vec<i64> = ids_a.iter().chain(&ids_b).copied().collect();
    all.sort();
    assert_eq!(all, (1..=40).collect::<Vec<_>>());
    // Nothing again; a new row goes to its slot's host only.
    db.exec("INSERT INTO $s.t VALUES (41, 'x'), (42, 'y')")
        .await;
    a.catch_up(&out_a).await.unwrap();
    b.catch_up(&out_b).await.unwrap();
    assert_eq!(ids(out_a.take()), [41]);
    assert_eq!(ids(out_b.take()), [42]);
    // Slot 1 moves to b (its file holds no cursor for it): b starts it at
    // the node's cursor (none here), so it sends slot 1's rows again: with
    // state on the server, the slot's cursor goes with it.
    let moved = db
        .engine(b_dir.path(), settings)
        .await
        .with_slots(host(1..4));
    moved.catch_up(&out_b).await.unwrap();
    assert!(ids(out_b.take()).iter().all(|id| id % 4 == 1));
}

/// A key template (the claim's `key_template`): each row goes to the host
/// of its rendered key's slot, as the hub renders it.
#[tokio::test(flavor = "multi_thread")]
async fn rows_split_by_a_key_template() {
    use flwrs_plugin::plugin::partition::{slot_of, text_hash};
    use flwrs_plugin::plugin::slots::{ClaimTemplate, Held, Slots};
    let db = Db::sqlite();
    let values: Vec<String> = (1..=20).map(|i| format!("({i}, 'v{}')", i % 5)).collect();
    db.exec(&format!("INSERT INTO $s.t VALUES {}", values.join(", ")))
        .await;
    let settings = json!({"query": "SELECT id, v FROM $s.t ORDER BY id", "emit": "all"});
    let host = |slots: std::ops::Range<u32>| {
        let s = Slots::new();
        s.hold_for_tests(Held {
            enabled: true,
            slots: 4,
            epochs: slots.map(|slot| (slot, 1)).collect(),
            key_template: Some(std::sync::Arc::new(ClaimTemplate::new("group-{{ v }}"))),
            ..Default::default()
        });
        s
    };
    let (a_dir, b_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = db
        .engine(a_dir.path(), settings.clone())
        .await
        .with_slots(host(0..2));
    let b = db
        .engine(b_dir.path(), settings)
        .await
        .with_slots(host(2..4));
    let (out_a, out_b) = (Collect::default(), Collect::default());
    a.pass(&out_a).await.unwrap();
    b.pass(&out_b).await.unwrap();
    let slot = |row: &Json| {
        slot_of(
            text_hash(&format!("group-{}", row["v"].as_str().unwrap())),
            4,
        )
    };
    let (rows_a, rows_b) = (out_a.take(), out_b.take());
    assert!(rows_a.iter().all(|r| slot(r) < 2), "{rows_a:?}");
    assert!(rows_b.iter().all(|r| slot(r) >= 2), "{rows_b:?}");
    assert_eq!(rows_a.len() + rows_b.len(), 20);
}
