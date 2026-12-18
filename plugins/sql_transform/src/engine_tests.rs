//! The result modes and error policies against a PostgreSQL server
//! (`FLWRS_TEST_POSTGRES`), MySQL and MariaDB servers (`FLWRS_TEST_MYSQL`,
//! `FLWRS_TEST_MARIADB`; each skipped without its variable) and a SQLite
//! file.

use super::*;
use crate::configure::{describe, schemas};
use crate::settings::Form;
use flwrs_plugin_kit::sql::Credentials;
use flwrs_plugin_kit::sql::postgres::test_config;
use serde_json::{Value as Json, json};

fn engine_args(query: &str, extra: Json) -> Option<Json> {
    let config = test_config()?;
    let mut args = json!({
        "connection": {"type": "postgres", "url": config.url, "tls": "disable"},
        "query": query,
        "in_schema": {"fields": [{"key": "n", "type": "I64"}]},
    });
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    Some(args)
}

async fn engine(args: Json) -> Engine {
    let settings = Form::parse(&args).unwrap().check().unwrap();
    let described = describe(&settings).await.unwrap();
    let (_, out, _) = schemas(&settings, &described).unwrap();
    let db = Database::connect(&settings.connection.connection, &Credentials::default())
        .await
        .unwrap();
    Engine::new(db, settings, out)
}

fn n(v: i64) -> Value {
    Value::Object(vec![("n".into(), Value::I64(v))])
}

fn plain(p: &PluginPayload) -> Json {
    flwrs_types::json::to_json(&Value::from_payload(p)).unwrap()
}

fn outputs(o: Outcome) -> Vec<Json> {
    match o {
        Outcome::Out(p) => p.iter().map(plain).collect(),
        other => panic!("{other:?}"),
    }
}

const SERIES: &str = "SELECT i, i * 2 AS twice FROM generate_series(1, :n::int8) AS i";

#[tokio::test(flavor = "multi_thread")]
async fn each_all_and_limits() {
    let Some(args) = engine_args(SERIES, json!({"result": "each"})) else {
        return;
    };
    let mut e = engine(args).await;
    assert_eq!(
        outputs(e.process(n(2), None).await),
        [
            json!({"n": 2, "i": 1, "twice": 2}),
            json!({"n": 2, "i": 2, "twice": 4})
        ]
    );
    // No row: emitted with nulls (the default).
    assert_eq!(
        outputs(e.process(n(0), None).await),
        [json!({"n": 0, "i": null, "twice": null})]
    );

    let args = engine_args(
        SERIES,
        json!({"result": "all", "output": "rows", "max_rows": 3}),
    )
    .unwrap();
    let mut e = engine(args).await;
    assert_eq!(
        outputs(e.process(n(2), None).await),
        [json!({"n": 2, "rows": [{"i": 1, "twice": 2}, {"i": 2, "twice": 4}]})]
    );
    assert_eq!(
        outputs(e.process(n(0), None).await),
        [json!({"n": 0, "rows": []})]
    );
    let Outcome::Refused {
        message,
        retry: false,
    } = e.process(n(4), None).await
    else {
        panic!()
    };
    assert!(message.contains("more than max_rows"), "{message}");

    let args = engine_args(
        SERIES,
        json!({"result": "first", "output": "row", "on_empty": "drop"}),
    )
    .unwrap();
    let mut e = engine(args).await;
    assert_eq!(
        outputs(e.process(n(5), None).await),
        [json!({"n": 5, "row": {"i": 1, "twice": 2}})]
    );
    assert!(matches!(e.process(n(0), None).await, Outcome::Dropped(_)));
}

#[tokio::test(flavor = "multi_thread")]
async fn errors_by_policy() {
    // 1 / 0 fails at run time (22012), not when described.
    let query = "SELECT 1 / :n::int8 AS q";
    let Some(args) = engine_args(query, json!({"on_error": "emit"})) else {
        return;
    };
    let mut e = engine(args).await;
    assert_eq!(
        outputs(e.process(n(1), None).await),
        [json!({"n": 1, "q": 1})]
    );
    let out = outputs(e.process(n(0), None).await);
    assert!(
        out[0]["sql_error"]
            .as_str()
            .unwrap()
            .contains("division by zero"),
        "{out:?}"
    );
    let args = engine_args(query, json!({"on_error": "drop"})).unwrap();
    let mut e = engine(args).await;
    assert!(matches!(e.process(n(0), None).await, Outcome::Dropped(_)));
    let args = engine_args(query, json!({})).unwrap();
    let mut e = engine(args).await;
    assert!(matches!(
        e.process(n(0), None).await,
        Outcome::Refused { retry: false, .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn metadata_and_count() {
    let query = "SELECT :@event_id AS id, :@payload::jsonb -> 'n' AS raw";
    let Some(args) = engine_args(query, json!({})) else {
        return;
    };
    let mut e = engine(args).await;
    let meta = EventMetadata {
        event_id: "e1".into(),
        ..Default::default()
    };
    assert_eq!(
        outputs(e.process(n(7), Some(&meta)).await),
        [json!({"n": 7, "id": "e1", "raw": "7"})]
    );
    let args = engine_args(
        "SELECT 1 WHERE :n::int8 > 0",
        json!({"result": "count", "output": "c"}),
    )
    .unwrap();
    let mut e = engine(args).await;
    assert_eq!(
        outputs(e.process(n(1), None).await),
        [json!({"n": 1, "c": 1})]
    );
}

/// A SQLite file with `nums` (1 to 5, and twice each).
fn sqlite_args(dir: &std::path::Path, query: &str, extra: Json) -> Json {
    let config = flwrs_plugin_kit::sql::sqlite::test_database(
        dir,
        "CREATE TABLE nums (i INTEGER PRIMARY KEY, twice INTEGER);
         INSERT INTO nums SELECT value, value * 2 FROM json_each('[1,2,3,4,5]');",
    );
    let mut args = json!({
        "connection": {"type": "sqlite", "path": config.path},
        "query": query,
        "in_schema": {"fields": [{"key": "n", "type": "I64"}]},
    });
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    args
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_modes_errors_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let nums = "SELECT i, twice FROM nums WHERE i <= :n ORDER BY i";
    let mut e = engine(sqlite_args(dir.path(), nums, json!({"result": "each"}))).await;
    assert_eq!(
        outputs(e.process(n(2), None).await),
        [
            json!({"n": 2, "i": 1, "twice": 2}),
            json!({"n": 2, "i": 2, "twice": 4})
        ]
    );
    let mut e = engine(sqlite_args(
        dir.path(),
        nums,
        json!({"result": "all", "output": "rows", "max_rows": 3}),
    ))
    .await;
    assert_eq!(
        outputs(e.process(n(1), None).await),
        [json!({"n": 1, "rows": [{"i": 1, "twice": 2}]})]
    );
    assert!(matches!(
        e.process(n(4), None).await,
        Outcome::Refused { retry: false, .. }
    ));

    // An expression has no type: text, unless row_schema gives one.
    let sum = "SELECT sum(twice) AS total FROM nums WHERE i <= :n";
    let mut e = engine(sqlite_args(dir.path(), sum, json!({}))).await;
    assert_eq!(
        outputs(e.process(n(3), None).await),
        [json!({"n": 3, "total": "12"})]
    );
    let mut e = engine(sqlite_args(
        dir.path(),
        sum,
        json!({"row_schema": {"fields": [{"key": "total", "type": "U64"}]}}),
    ))
    .await;
    assert_eq!(
        outputs(e.process(n(3), None).await),
        [json!({"n": 3, "total": 12})]
    );

    // Malformed JSON fails at run time.
    let bad = "SELECT json(CASE WHEN :n = 0 THEN '{' ELSE '1' END) AS q";
    let mut e = engine(sqlite_args(dir.path(), bad, json!({"on_error": "emit"}))).await;
    let out = outputs(e.process(n(0), None).await);
    assert!(
        out[0]["sql_error"]
            .as_str()
            .unwrap()
            .contains("malformed JSON"),
        "{out:?}"
    );

    let meta_query = "SELECT :@event_id AS id, json_extract(:@payload, '$.n') AS raw";
    let mut e = engine(sqlite_args(dir.path(), meta_query, json!({}))).await;
    let meta = EventMetadata {
        event_id: "e1".into(),
        ..Default::default()
    };
    assert_eq!(
        outputs(e.process(n(7), Some(&meta)).await),
        [json!({"n": 7, "id": "e1", "raw": "7"})]
    );
    let mut e = engine(sqlite_args(
        dir.path(),
        "UPDATE nums SET twice = twice WHERE i <= :n",
        json!({"result": "count", "output": "c"}),
    ))
    .await;
    assert_eq!(
        outputs(e.process(n(4), None).await),
        [json!({"n": 4, "c": 4})]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_modes_errors_and_metadata() {
    for (server, config, _drop) in flwrs_plugin_kit::sql::mysql::test_configs().await {
        let args = |query: &str, extra: Json| {
            let mut args = json!({
                "connection": {"type": "mysql", "url": config.url, "tls": "disable"},
                "query": query,
                "in_schema": {"fields": [{"key": "n", "type": "I64"}]},
            });
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            args
        };
        let setup = engine(args(
            "INSERT INTO nums VALUES (1, 2), (2, 4), (3, 6), (4, 8), (5, :n)",
            json!({"result": "count", "output": "c"}),
        ));
        // The table first: the configurator's describe needs it.
        {
            let db = flwrs_plugin_kit::sql::db::Database::new(
                &flwrs_plugin_kit::sql::ConnectionConfig::Mysql(config.clone()),
                &flwrs_plugin_kit::sql::Credentials::default(),
            )
            .unwrap();
            db.execute(
                "CREATE TABLE nums (i BIGINT PRIMARY KEY, twice BIGINT)",
                vec![],
            )
            .await
            .unwrap();
        }
        let mut setup = setup.await;
        assert_eq!(
            outputs(setup.process(n(10), None).await),
            [json!({"n": 10, "c": 5})],
            "{server}"
        );

        let nums = "SELECT i, twice FROM nums WHERE i <= :n ORDER BY i";
        let mut e = engine(args(nums, json!({"result": "each"}))).await;
        assert_eq!(
            outputs(e.process(n(2), None).await),
            [
                json!({"n": 2, "i": 1, "twice": 2}),
                json!({"n": 2, "i": 2, "twice": 4})
            ],
            "{server}"
        );
        let mut e = engine(args(
            nums,
            json!({"result": "all", "output": "rows", "max_rows": 3}),
        ))
        .await;
        assert!(matches!(
            e.process(n(4), None).await,
            Outcome::Refused { retry: false, .. }
        ));

        // SUM is a DECIMAL: text (lossless), as Postgres' numeric; a cast
        // makes it a number.
        let sum = "SELECT SUM(twice) AS total FROM nums WHERE i <= :n";
        let mut e = engine(args(sum, json!({}))).await;
        assert_eq!(
            outputs(e.process(n(3), None).await),
            [json!({"n": 3, "total": "12"})],
            "{server}"
        );
        let sum = "SELECT CAST(SUM(twice) AS UNSIGNED) AS total FROM nums WHERE i <= :n";
        let mut e = engine(args(sum, json!({}))).await;
        assert_eq!(
            outputs(e.process(n(3), None).await),
            [json!({"n": 3, "total": 12})],
            "{server}"
        );

        // A subquery with more than one row fails at run time.
        let bad = "SELECT (SELECT i FROM nums WHERE i <= :n) AS q";
        let mut e = engine(args(bad, json!({"on_error": "emit"}))).await;
        let out = outputs(e.process(n(5), None).await);
        assert!(
            out[0]["sql_error"].as_str().unwrap().contains("1242"),
            "{server}: {out:?}"
        );

        let meta_query = "SELECT CAST(:@event_id AS CHAR) AS id, JSON_UNQUOTE(JSON_EXTRACT(:@payload, '$.n')) AS raw";
        let mut e = engine(args(meta_query, json!({}))).await;
        let meta = EventMetadata {
            event_id: "e1".into(),
            ..Default::default()
        };
        assert_eq!(
            outputs(e.process(n(7), Some(&meta)).await),
            [json!({"n": 7, "id": "e1", "raw": "7"})],
            "{server}"
        );
        let mut e = engine(args(
            "UPDATE nums SET twice = twice WHERE i <= :n",
            json!({"result": "count", "output": "c"}),
        ))
        .await;
        assert_eq!(
            outputs(e.process(n(4), None).await),
            [json!({"n": 4, "c": 4})],
            "{server}"
        );
    }
}
