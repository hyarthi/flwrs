use super::*;
use pbjson_types::Timestamp;

const SETUP: &str = "
    CREATE TABLE t (
        id INTEGER PRIMARY KEY,
        name VARCHAR(20) NOT NULL,
        score REAL,
        amount NUMERIC,
        ok BOOLEAN,
        at DATETIME,
        doc JSON,
        raw BLOB,
        anything,
        parent INTEGER REFERENCES t (id)
    );
";

#[tokio::test]
async fn describes_by_declared_type() {
    let dir = tempfile::tempdir().unwrap();
    let lite = Sqlite::connect(&test_database(dir.path(), SETUP))
        .await
        .unwrap();
    let d = lite
        .describe_sql("SELECT *, count(*) OVER () AS n FROM t WHERE id > :min AND name = :who.name OR id = :min")
        .await
        .unwrap();
    assert!(
        d.sql.contains("id > ?1 AND name = ?2 OR id = ?1"),
        "{}",
        d.sql
    );
    assert_eq!(d.params.len(), 2);
    let types: Vec<(&str, FieldType, bool)> = d
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.field.r#type(), c.dynamic))
        .collect();
    use FieldType as F;
    assert_eq!(
        types,
        [
            ("id", F::I64, false),
            ("name", F::String, false),
            ("score", F::F64, false),
            ("amount", F::F64, false),
            ("ok", F::Bool, false),
            ("at", F::Datetime, false),
            ("doc", F::String, false),
            ("raw", F::Bytes, false),
            ("anything", F::String, true),
            ("parent", F::I64, false),
            ("n", F::String, true),
        ]
    );
    assert_eq!(d.columns[6].db_type, "json");

    for (sql, needle) in [
        ("SELECT * FROM nope", "no such table"),
        ("SELEC 1", "syntax error"),
        ("SELECT ?", "positional parameters (?)"),
        ("SELECT $x, @y", "2 parameters where 0"),
        ("SELECT 1; SELECT 2", "one statement only"),
    ] {
        let problems = lite.describe_sql(sql).await.unwrap_err().unwrap();
        assert!(problems.join(" ").contains(needle), "{sql}: {problems:?}");
    }
}

#[tokio::test]
async fn values_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let lite = Sqlite::connect(&test_database(dir.path(), SETUP))
        .await
        .unwrap();
    let insert = lite
        .describe_sql(
            "INSERT INTO t (id, name, score, amount, ok, at, doc, raw, anything) \
             VALUES (:id, :name, :score, :amount, :ok, :at, :doc, :raw, :anything)",
        )
        .await
        .unwrap();
    assert!(insert.columns.is_empty());
    let at = Timestamp {
        seconds: 1_765_000_000,
        nanos: 250_000_000,
    };
    let row = vec![
        Value::U32(1),
        Value::String("ada".into()),
        Value::F32(0.5),
        Value::I64(12),
        Value::Bool(true),
        Value::DateTime(at),
        Value::Object(vec![("a".into(), Value::I64(1))]),
        Value::Bytes(vec![0, 255]),
        Value::I64(7),
    ];
    assert_eq!(lite.execute(&insert.sql, row).await.unwrap(), 1);
    let read = lite
        .describe_sql("SELECT *, at || '' AS stamp_text, typeof(at) AS kind FROM t")
        .await
        .unwrap();
    let rows = lite
        .query(&read.sql, vec![], Arc::new(read.columns.clone()))
        .await
        .unwrap();
    assert_eq!(
        rows[0],
        [
            Value::I64(1),
            Value::String("ada".into()),
            Value::F64(0.5),
            Value::F64(12.0),
            Value::Bool(true),
            Value::DateTime(at),
            Value::String(r#"{"a":1}"#.into()),
            Value::Bytes(vec![0, 255]),
            // Dynamic columns come as stored.
            Value::I64(7),
            Value::Null,
            Value::String("2025-12-06 05:46:40.25".into()),
            Value::String("text".into()),
        ]
    );
    // SQLite's own times read as datetimes.
    let now = lite
        .describe_sql("SELECT CAST(CURRENT_TIMESTAMP AS DATETIME) AS now, julianday('now') AS jd")
        .await
        .unwrap();
    assert!(now.columns.iter().all(|c| c.dynamic));
    // A u64 past SQLite's integers is the event's fault.
    let e = lite
        .execute(
            &insert.sql,
            vec![
                Value::U64(u64::MAX),
                Value::String("x".into()),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
            ],
        )
        .await
        .unwrap_err();
    assert!(!e.retryable && e.message.contains("larger"), "{e:?}");
}

#[tokio::test]
async fn refusals_and_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let config = test_database(dir.path(), SETUP);
    let lite = Sqlite::connect(&config).await.unwrap();
    let insert = lite
        .describe_sql("INSERT INTO t (id, name, parent) VALUES (:id, :name, :parent)")
        .await
        .unwrap();
    let row = |id: i64, name: Option<&str>, parent: Option<i64>| {
        vec![
            Value::I64(id),
            name.map_or(Value::Null, |n| Value::String(n.into())),
            parent.map_or(Value::Null, Value::I64),
        ]
    };
    // One refused (NOT NULL): none written.
    let e = lite
        .execute_all(
            &insert.sql,
            vec![row(1, Some("a"), None), row(2, None, None)],
        )
        .await
        .unwrap_err();
    assert!(!e.retryable && e.message.contains("NOT NULL"), "{e:?}");
    // Foreign keys are on.
    let e = lite
        .execute(&insert.sql, row(3, Some("c"), Some(99)))
        .await
        .unwrap_err();
    assert!(e.message.contains("FOREIGN KEY"), "{e:?}");
    lite.execute_all(
        &insert.sql,
        vec![row(1, Some("a"), None), row(2, Some("b"), Some(1))],
    )
    .await
    .unwrap();
    let count = lite
        .describe_sql("SELECT count(*) AS n FROM t")
        .await
        .unwrap();
    let rows = lite
        .query(&count.sql, vec![], Arc::new(count.columns.clone()))
        .await
        .unwrap();
    assert_eq!(rows, [[Value::I64(2)]]);

    // Read-only: writes refused for good.
    let ro = Sqlite::connect(&SqliteConfig {
        read_only: true,
        ..config.clone()
    })
    .await
    .unwrap();
    let e = ro
        .execute(&insert.sql, row(4, Some("d"), None))
        .await
        .unwrap_err();
    assert!(!e.retryable && e.message.contains("readonly"), "{e:?}");

    // A missing file may come later.
    let missing = SqliteConfig {
        path: dir.path().join("nope.db").to_string_lossy().into_owned(),
        ..config.clone()
    };
    let e = Sqlite::connect(&missing).await.err().unwrap();
    assert!(e.retryable && e.message.contains("no such file"), "{e:?}");
    assert!(!dir.path().join("nope.db").exists());

    // A statement past its time is stopped, and may pass later.
    let slow = Sqlite::connect(&SqliteConfig {
        statement_timeout_ms: Some(100),
        ..config
    })
    .await
    .unwrap();
    let forever = slow
        .describe_sql(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT max(x) AS m FROM c",
        )
        .await
        .unwrap();
    let e = slow
        .query(&forever.sql, vec![], Arc::new(forever.columns.clone()))
        .await
        .unwrap_err();
    assert!(
        e.retryable && e.message.contains("statement_timeout_ms"),
        "{e:?}"
    );
    // The connection is still good.
    assert_eq!(
        slow.query(&count.sql, vec![], Arc::new(count.columns.clone()))
            .await
            .unwrap(),
        [[Value::I64(2)]]
    );
}
