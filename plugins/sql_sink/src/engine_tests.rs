//! Batches against a PostgreSQL server (`FLWRS_TEST_POSTGRES`), MySQL and
//! MariaDB servers (`FLWRS_TEST_MYSQL`, `FLWRS_TEST_MARIADB`; each skipped
//! without its variable) and a SQLite file.

use super::*;
use crate::settings::Form;
use flwrs_plugin_kit::sql::postgres::{self as pg, Postgres, test_config};
use flwrs_plugin_kit::sql::{ConnectionConfig, Credentials};
use serde_json::json;
use std::sync::Arc;

fn row(id: i64, name: Option<&str>) -> Value {
    Value::Object(vec![
        ("id".into(), Value::I64(id)),
        (
            "name".into(),
            name.map_or(Value::Null, |n| Value::String(n.into())),
        ),
    ])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_event_fails_alone() {
    let Some(config) = test_config() else { return };
    let table = format!("pg_temp.batch_{}", std::process::id());
    let args = json!({
        "connection": {"type": "postgres", "url": config.url, "tls": "disable", "max_connections": 1},
        "statement": format!("INSERT INTO {table} VALUES (:id, :name)"),
        "in_schema": {"fields": [{"key": "id", "type": "I64"}, {"key": "name", "type": "STRING"}]},
    });
    let settings = Form::parse(&args).unwrap().check().unwrap();
    let ConnectionConfig::Postgres(pg_config) = &settings.connection.connection else {
        unreachable!()
    };
    // One connection, so the temporary table is there for every statement.
    let pg = Postgres::connect(pg_config, &Credentials::default())
        .await
        .unwrap();
    {
        let client = pg.client().await.unwrap();
        pg::execute(
            &client,
            &format!(
                "CREATE TEMPORARY TABLE {} (id int8 PRIMARY KEY, name text NOT NULL)",
                &table[8..]
            ),
            &[],
        )
        .await
        .unwrap();
    }
    let sql = match &settings.target {
        crate::settings::Target::Statement(s) => s.clone(),
        _ => unreachable!(),
    };
    let engine = Engine::new(Database::Postgres(pg), &settings, sql);
    refused_alone(engine, &table, "null value").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_event_fails_alone_in_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let config = flwrs_plugin_kit::sql::sqlite::test_database(
        dir.path(),
        "CREATE TABLE batch (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
    );
    let args = json!({
        "connection": {"type": "sqlite", "path": config.path},
        "statement": "INSERT INTO batch VALUES (:id, :name)",
        "in_schema": {"fields": [{"key": "id", "type": "I64"}, {"key": "name", "type": "STRING"}]},
    });
    let settings = Form::parse(&args).unwrap().check().unwrap();
    let db = Database::new(&settings.connection.connection, &Credentials::default()).unwrap();
    let sql = match &settings.target {
        crate::settings::Target::Statement(s) => s.clone(),
        _ => unreachable!(),
    };
    refused_alone(Engine::new(db, &settings, sql), "batch", "NOT NULL").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_event_fails_alone_in_mysql() {
    for (server, config, _drop) in flwrs_plugin_kit::sql::mysql::test_configs().await {
        let args = json!({
            "connection": {"type": "mysql", "url": config.url, "tls": "disable"},
            "statement": "INSERT INTO batch VALUES (:id, :name)",
            "in_schema": {"fields": [{"key": "id", "type": "I64"}, {"key": "name", "type": "STRING"}]},
        });
        let settings = Form::parse(&args).unwrap().check().unwrap();
        let db = Database::new(&settings.connection.connection, &Credentials::default()).unwrap();
        db.execute(
            "CREATE TABLE batch (id BIGINT PRIMARY KEY, name TEXT NOT NULL)",
            vec![],
        )
        .await
        .unwrap();
        let sql = match &settings.target {
            crate::settings::Target::Statement(s) => s.clone(),
            _ => unreachable!(),
        };
        eprintln!("{server}");
        refused_alone(Engine::new(db, &settings, sql), "batch", "cannot be null").await;
    }
}

/// A batch with a refused event in the middle: the others are written.
async fn refused_alone(mut engine: Engine, table: &str, refusal: &str) {
    let mut outcomes = vec![];
    let batch: Vec<Job> = [row(1, Some("a")), row(2, None), row(3, Some("c"))]
        .into_iter()
        .map(|payload| {
            let (done, outcome) = oneshot::channel();
            outcomes.push(outcome);
            Job {
                payload,
                meta: None,
                done,
            }
        })
        .collect();
    engine.write(batch).await;
    let mut results = vec![];
    for o in outcomes {
        results.push(o.await.unwrap());
    }
    assert!(results[0].is_ok() && results[2].is_ok(), "{results:?}");
    let e = results[1].as_ref().unwrap_err();
    assert!(!e.retryable && e.message.contains(refusal), "{e:?}");
    let read = engine
        .db
        .describe_sql(&format!("SELECT id FROM {table} ORDER BY id"))
        .await
        .unwrap();
    let rows = engine
        .db
        .query(&read.sql, &Arc::new(read.columns), vec![])
        .await
        .unwrap();
    assert_eq!(rows, [[Value::I64(1)], [Value::I64(3)]]);
}
