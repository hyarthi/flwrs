//! Against the servers `FLWRS_TEST_MYSQL` and `FLWRS_TEST_MARIADB` name
//! (skipped without them), each test in a fresh database.

use super::*;
use flwrs_plugin::schema::payload::field_type::Enum as F;
use pbjson_types::Timestamp;

const SETUP: &[&str] = &["CREATE TABLE t (
        id BIGINT PRIMARY KEY,
        name VARCHAR(20) NOT NULL,
        small SMALLINT,
        big_u BIGINT UNSIGNED,
        score DOUBLE,
        ratio FLOAT,
        amount DECIMAL(12, 3),
        ok BOOLEAN,
        flag BIT(1),
        at DATETIME(6),
        stamp TIMESTAMP(3) NULL,
        day DATE,
        span TIME,
        doc JSON,
        raw VARBINARY(64),
        kind ENUM('a', 'b'),
        parent BIGINT,
        FOREIGN KEY (parent) REFERENCES t (id)
    ) ENGINE = InnoDB"];

/// Each server's database (dropped with the third).
async fn servers() -> Vec<(String, Mysql, crate::sql::testing::Cleanup)> {
    let mut out = vec![];
    for (name, config, cleanup) in test_configs().await {
        let my = Mysql::connect(&config, &Credentials::default())
            .await
            .unwrap();
        let mut conn = my.conn().await.unwrap();
        for sql in SETUP {
            conn.query_drop(*sql).await.unwrap();
        }
        out.push((name, my, cleanup));
    }
    out
}

#[tokio::test]
async fn describes_columns() {
    for (server, my, _drop) in servers().await {
        let d = my
            .describe_sql(
                "SELECT *, count(*) OVER () AS n, NULL AS nothing FROM t WHERE id > :min AND name = :who.name OR id = :min",
            )
            .await
            .unwrap();
        assert!(d.sql.contains("id > ? AND name = ? OR id = ?"), "{}", d.sql);
        assert_eq!(d.params.len(), 3);
        let types: Vec<(&str, F)> = d
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.field.r#type()))
            .collect();
        let mariadb = my.is_mariadb().unwrap();
        assert_eq!(mariadb, server == "FLWRS_TEST_MARIADB");
        assert_eq!(
            types,
            [
                ("id", F::I64),
                ("name", F::String),
                ("small", F::I32),
                ("big_u", F::U64),
                ("score", F::F64),
                ("ratio", F::F32),
                ("amount", F::String),
                ("ok", F::Bool),
                ("flag", F::Bool),
                ("at", F::Datetime),
                ("stamp", F::Datetime),
                ("day", F::String),
                ("span", F::String),
                // MariaDB's JSON is LONGTEXT.
                ("doc", F::String),
                ("raw", F::Bytes),
                ("kind", F::String),
                ("parent", F::I64),
                ("n", F::I64),
                ("nothing", F::String),
            ],
            "{server}"
        );
        assert!(d.columns.last().unwrap().dynamic, "{server}");
        for (sql, needle) in [
            ("SELECT * FROM nope", "1146"),
            ("SELEC 1", "1064"),
            ("SELECT ?", "positional parameters (?)"),
            ("SELECT 1; SELECT 2", "1064"),
        ] {
            let problems = my.describe_sql(sql).await.unwrap_err().unwrap();
            assert!(
                problems.join(" ").contains(needle),
                "{server}: {sql}: {problems:?}"
            );
        }
    }
}

#[tokio::test]
async fn values_round_trip() {
    for (server, my, _drop) in servers().await {
        let insert = my
            .describe_sql(
                "INSERT INTO t (id, name, small, big_u, score, ratio, amount, ok, flag, at, stamp, day, span, doc, raw, kind) \
                 VALUES (:id, :name, :small, :big_u, :score, :ratio, :amount, :ok, :flag, :at, :stamp, :day, :span, :doc, :raw, :kind)",
            )
            .await
            .unwrap();
        let at = Timestamp {
            seconds: 1_765_620_000,
            nanos: 250_000_000,
        };
        let values = vec![
            Value::I64(1),
            Value::String("ünï".into()),
            Value::I32(-7),
            Value::U64(u64::MAX),
            Value::F64(2.5),
            Value::F32(0.5),
            Value::String("12.345".into()),
            Value::Bool(true),
            Value::Bool(true),
            Value::DateTime(at),
            Value::DateTime(at),
            Value::String("2026-12-13".into()),
            Value::String("26:00:01".into()),
            Value::Object(vec![("a".into(), Value::I64(1))]),
            Value::Bytes(vec![0, 255, 1]),
            Value::String("b".into()),
        ];
        assert_eq!(
            my.execute(&insert.sql, values).await.unwrap(),
            1,
            "{server}"
        );
        let select = my
            .describe_sql("SELECT * FROM t WHERE id = :id")
            .await
            .unwrap();
        let rows = my
            .query(&select.sql, vec![Value::I64(1)], &select.columns)
            .await
            .unwrap();
        let row = &rows[0];
        assert_eq!(row[1], Value::String("ünï".into()), "{server}");
        assert_eq!(row[2], Value::I32(-7));
        assert_eq!(row[3], Value::U64(u64::MAX));
        assert_eq!(row[4], Value::F64(2.5));
        assert_eq!(row[5], Value::F32(0.5));
        assert_eq!(row[6], Value::String("12.345".into()));
        assert_eq!(row[7], Value::Bool(true));
        assert_eq!(row[8], Value::Bool(true), "{server}: BIT(1)");
        assert_eq!(row[9], Value::DateTime(at), "{server}: DATETIME");
        assert_eq!(row[10], Value::DateTime(at), "{server}: TIMESTAMP in UTC");
        assert_eq!(row[11], Value::String("2026-12-13".into()));
        assert_eq!(row[12], Value::String("26:00:01".into()));
        let Value::String(doc) = &row[13] else {
            panic!("{server}: {:?}", row[13])
        };
        assert_eq!(doc.replace(' ', ""), "{\"a\":1}");
        assert_eq!(row[14], Value::Bytes(vec![0, 255, 1]));
        assert_eq!(row[15], Value::String("b".into()));
        assert_eq!(row[16], Value::Null);
        // The session is UTC: the server's own clock agrees.
        let now = my
            .describe_sql("SELECT UTC_TIMESTAMP() = NOW() AS same")
            .await
            .unwrap();
        let rows = my.query(&now.sql, vec![], &now.columns).await.unwrap();
        // (MySQL types a comparison BIGINT, MariaDB INT.)
        assert!(
            matches!(rows[0][0], Value::I64(1) | Value::I32(1)),
            "{server}: {:?}",
            rows[0][0]
        );
        // A number too large for a parameter type isn't an error of ours:
        // MySQL refuses it into a smaller column.
        let e = my
            .execute(
                "UPDATE t SET small = ? WHERE id = ?",
                vec![Value::I64(1 << 40), Value::I64(1)],
            )
            .await
            .unwrap_err();
        assert!(!e.retryable, "{server}: {e}");
        // UPDATE counts the rows it matched, changed or not.
        let n = my
            .execute("UPDATE t SET name = name WHERE id = ?", vec![Value::I64(1)])
            .await
            .unwrap();
        assert_eq!(n, 1, "{server}");
    }
}

#[tokio::test]
async fn refusals_and_transactions() {
    for (server, my, _drop) in servers().await {
        let insert = "INSERT INTO t (id, name, parent) VALUES (?, ?, ?)";
        // A NOT NULL refusal undoes the batch.
        let e = my
            .execute_all(
                insert,
                vec![
                    vec![Value::I64(1), Value::String("a".into()), Value::Null],
                    vec![Value::I64(2), Value::Null, Value::Null],
                ],
            )
            .await
            .unwrap_err();
        assert!(!e.retryable, "{server}: {e}");
        let count = "SELECT count(*) AS n FROM t";
        let d = my.describe_sql(count).await.unwrap();
        let rows = my.query(&d.sql, vec![], &d.columns).await.unwrap();
        assert_eq!(rows[0][0], Value::I64(0), "{server}");
        // Foreign keys.
        let e = my
            .execute(
                insert,
                vec![Value::I64(3), Value::String("c".into()), Value::I64(99)],
            )
            .await
            .unwrap_err();
        assert!(e.message.contains("1452"), "{server}: {e}");
        // A statement that runs too long is stopped, and may be tried again.
        let (slow_config, _drop) = test_database(&std::env::var(&server).unwrap()).await;
        let slow = Mysql::connect(
            &MysqlConfig {
                statement_timeout_ms: Some(200),
                ..slow_config
            },
            &Credentials::default(),
        )
        .await
        .unwrap();
        let d = slow.describe_sql("SELECT SLEEP(5) AS s").await.unwrap();
        let started = std::time::Instant::now();
        let result = slow.query(&d.sql, vec![], &d.columns).await;
        assert!(started.elapsed() < Duration::from_secs(3), "{server}");
        match result {
            // MySQL's SLEEP returns 1 when it's interrupted.
            Ok(rows) => assert_eq!(rows[0][0], Value::I64(1), "{server}"),
            Err(e) => assert!(e.retryable, "{server}: {e}"),
        }
        // A server that isn't there: retryable.
        let away = Mysql::connect(
            &MysqlConfig {
                url: "mysql://flwrs@127.0.0.1:1/x".into(),
                tls: TlsMode::Disable,
                max_connections: None,
                connect_timeout_ms: Some(2000),
                statement_timeout_ms: None,
                pooler: false,
                direct_url: None,
            },
            &Credentials::default(),
        )
        .await;
        assert!(away.err().unwrap().retryable);
    }
}

/// TLS, with the server's certificate checked against
/// `FLWRS_TEST_MYSQL_CA` (a certificate for 127.0.0.1).
#[tokio::test]
async fn tls() {
    let Ok(ca) = std::env::var("FLWRS_TEST_MYSQL_CA") else {
        return;
    };
    let ca = std::fs::read(ca).unwrap();
    for (server, config, _drop) in test_configs().await {
        let config = MysqlConfig {
            tls: TlsMode::VerifyFull,
            ..config
        };
        let credentials = Credentials {
            ca: Some(ca.clone()),
            ..Default::default()
        };
        let my = Mysql::connect(&config, &credentials).await.unwrap();
        let d = my
            .describe_sql("SHOW SESSION STATUS LIKE 'Ssl_version'")
            .await
            .unwrap();
        let rows = my.query(&d.sql, vec![], &d.columns).await.unwrap();
        let Value::String(version) = &rows[0][1] else {
            panic!("{server}: {rows:?}")
        };
        assert!(version.starts_with("TLS"), "{server}: {version}");
        // Without the CA, the certificate isn't trusted.
        let e = Mysql::connect(&config, &Credentials::default())
            .await
            .err()
            .unwrap();
        assert!(e.message.contains("ertificate"), "{server}: {e}");
    }
}

/// Behind a pooler the plugin keeps the statement timeout itself: a
/// statement cut off is stopped on the server too, writes included, and the
/// next one gets a connection that works.
#[tokio::test(flavor = "multi_thread")]
async fn a_pooled_statement_is_stopped_in_time() {
    for (server, config, _drop) in test_configs().await {
        let my = Mysql::connect(
            &MysqlConfig {
                pooler: true,
                statement_timeout_ms: Some(300),
                max_connections: Some(1),
                ..config.clone()
            },
            &Credentials::default(),
        )
        .await
        .unwrap();
        my.execute("CREATE TABLE t (a INT)", vec![]).await.unwrap();
        my.execute("INSERT INTO t VALUES (0)", vec![])
            .await
            .unwrap();
        let value = async |sql: &str| {
            let d = my.describe_sql(sql).await.unwrap();
            my.query(&d.sql, vec![], &d.columns).await.unwrap()[0][0].clone()
        };
        // A write that waits for another transaction's lock.
        let other = Mysql::connect(&config, &Credentials::default())
            .await
            .unwrap();
        let mut conn = other.conn().await.unwrap();
        let mut tx = conn.start_transaction(TxOpts::default()).await.unwrap();
        tx.query_drop("SELECT a FROM t FOR UPDATE").await.unwrap();
        let started = std::time::Instant::now();
        let e = my
            .execute("UPDATE t SET a = a + 1", vec![])
            .await
            .unwrap_err();
        assert!(e.retryable, "{server}: {e}");
        assert!(e.message.contains("statement_timeout_ms"), "{server}: {e}");
        assert!(started.elapsed() < Duration::from_secs(2), "{server}");
        // Stopped on the server: it doesn't go on once the lock is free.
        tx.rollback().await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let a = value("SELECT a FROM t").await;
        assert!(matches!(a, Value::I32(0)), "{server}: it ran on: {a:?}");
        my.execute("DELETE FROM t", vec![]).await.unwrap();
        // A batch: each statement its own time.
        let batch = vec![vec![Value::F64(0.2)]; 4];
        my.execute_all("INSERT INTO t SELECT SLEEP(?)", batch)
            .await
            .unwrap();
        assert_eq!(
            value("SELECT COUNT(*) FROM t").await,
            Value::I64(4),
            "{server}"
        );
    }
}

/// Many clients at once, more than the pooler has server connections
/// (through ProxySQL; plain connections without it): nothing the plugins do
/// keeps one to itself.
#[tokio::test(flavor = "multi_thread")]
async fn clients_share_a_poolers_connections() {
    for (server, config, _drop) in test_configs().await {
        let mut clients = vec![];
        for _ in 0..12 {
            clients.push(
                Mysql::connect(&config, &Credentials::default())
                    .await
                    .unwrap(),
            );
        }
        clients[0]
            .execute("CREATE TABLE t (a BIGINT)", vec![])
            .await
            .unwrap();
        for round in 0..3 {
            let started = std::time::Instant::now();
            futures_util::future::try_join_all(clients.iter().map(|my| async {
                my.execute_all(
                    "INSERT INTO t VALUES (?)",
                    vec![vec![Value::I64(1)], vec![Value::I64(2)]],
                )
                .await?;
                let d = my.describe_sql("SELECT @@time_zone AS z").await.unwrap();
                let rows = my.query(&d.sql, vec![], &d.columns).await?;
                assert_eq!(rows[0][0], Value::String("+00:00".into()), "{server}");
                Ok::<_, SqlError>(())
            }))
            .await
            .unwrap_or_else(|e| panic!("{server}, round {round}: {e}"));
            assert!(started.elapsed() < Duration::from_secs(5), "{server}");
        }
    }
}
