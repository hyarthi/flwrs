//! Against a real server (`FLWRS_TEST_POSTGRES`; skipped without it).

use super::*;
use crate::sql::params::Meta;
use flwrs_plugin::schema::payload::field_type::Enum as FieldType;
use pbjson_types::Timestamp;

/// On the server itself: these keep things in their session.
async fn connect() -> Option<Postgres> {
    let config = test_config()?.direct().unwrap();
    Some(
        Postgres::connect(&config, &Credentials::default())
            .await
            .unwrap(),
    )
}

/// Every supported type: sent as a parameter, stored, read back.
#[tokio::test]
async fn values_round_trip() {
    let Some(pg) = connect().await else { return };
    let client = pg.client().await.unwrap();
    client
        .batch_execute(
            "DROP TYPE IF EXISTS pg_temp.mood CASCADE;
             CREATE TYPE pg_temp.mood AS ENUM ('ok', 'sad');
             CREATE TEMP TABLE t (
                 b bool, i2 int2, i4 int4, i8 int8, f4 float4, f8 float8, n numeric,
                 tx text, vc varchar(10), m pg_temp.mood, u uuid, j json, jb jsonb,
                 by bytea, ts timestamp, tz timestamptz, d date, ti time,
                 arr int4[], tarr text[]
             )",
        )
        .await
        .unwrap();
    let insert = "INSERT INTO t VALUES (:b, :i2, :i4, :i8, :f4, :f8, :n, :tx, :vc, :m, :u, :j, \
                  :jb, :by, :ts, :tz, :d, :ti, :arr, :tarr)";
    let described = describe(&client, insert).await.unwrap();
    assert_eq!(described.params.len(), 20);
    assert!(described.columns.is_empty());
    let time = Timestamp {
        seconds: 1_700_000_000,
        nanos: 123_456_000,
    };
    let values = vec![
        Value::Bool(true),
        Value::I32(-7),
        Value::String("42".into()),
        Value::I64(1 << 40),
        Value::F32(1.5),
        Value::F64(-2.25),
        Value::String("12345.678900".into()),
        Value::String("hello".into()),
        Value::I64(99),
        Value::String("sad".into()),
        Value::String("A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11".into()),
        Value::Object(vec![("a".into(), Value::I64(1))]),
        Value::String(r#"{"b": [1, 2]}"#.into()),
        Value::Bytes(vec![0, 1, 255]),
        Value::String("2024-02-29T12:00:00Z".into()),
        Value::DateTime(time),
        Value::String("2024-02-29".into()),
        Value::String("23:59:58.25".into()),
        Value::Array(vec![Value::I32(1), Value::Null, Value::I64(3)]),
        Value::Array(vec![]),
    ];
    let params: Vec<Param> = values.into_iter().map(Param).collect();
    let n = execute(&client, &described.sql, &params).await.unwrap();
    assert_eq!(n, 1);

    let select = describe(&client, "SELECT * FROM t").await.unwrap();
    let types: Vec<FieldType> = select.columns.iter().map(|c| c.field.r#type()).collect();
    use FieldType as F;
    assert_eq!(
        types,
        [
            F::Bool,
            F::I32,
            F::I32,
            F::I64,
            F::F32,
            F::F64,
            F::String,
            F::String,
            F::String,
            F::String,
            F::String,
            F::String,
            F::String,
            F::Bytes,
            F::Datetime,
            F::Datetime,
            F::String,
            F::String,
            F::Array,
            F::Array
        ]
    );
    assert_eq!(
        select.columns[18]
            .field
            .nested_type_definition
            .as_ref()
            .unwrap()
            .r#type(),
        F::I32
    );
    let rows = query(&client, &select.sql, &[]).await.unwrap();
    assert_eq!(
        rows[0],
        [
            Value::Bool(true),
            Value::I32(-7),
            Value::I32(42),
            Value::I64(1 << 40),
            Value::F32(1.5),
            Value::F64(-2.25),
            Value::String("12345.678900".into()),
            Value::String("hello".into()),
            Value::String("99".into()),
            Value::String("sad".into()),
            Value::String("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11".into()),
            Value::String(r#"{"a":1}"#.into()),
            Value::String(r#"{"b": [1, 2]}"#.into()),
            Value::Bytes(vec![0, 1, 255]),
            Value::DateTime(Timestamp {
                seconds: 1_709_208_000,
                nanos: 0
            }),
            Value::DateTime(time),
            Value::String("2024-02-29".into()),
            Value::String("23:59:58.25".into()),
            Value::Array(vec![Value::I32(1), Value::Null, Value::I32(3)]),
            Value::Array(vec![]),
        ]
    );
}

/// Types read as text, composites, domains and multi-dimensional arrays;
/// numerics compared with the server's own text.
#[tokio::test]
async fn columns_read_like_the_server_writes_them() {
    let Some(pg) = connect().await else { return };
    let client = pg.client().await.unwrap();
    client
        .batch_execute(
            "DROP TYPE IF EXISTS pg_temp.pair CASCADE;
             CREATE TYPE pg_temp.pair AS (a int4, b text);
             DROP DOMAIN IF EXISTS pg_temp.pos CASCADE;
             CREATE DOMAIN pg_temp.pos AS int8 CHECK (VALUE > 0);
             SET intervalstyle = iso_8601;",
        )
        .await
        .unwrap();
    let cases = [
        "0",
        "1",
        "-1",
        "0.001",
        "12345678901234567890.0000000001",
        "10000",
        "1e-20",
        "-99999.99990",
        "'NaN'",
    ];
    for case in cases {
        let sql = format!("SELECT {case}::numeric AS n, ({case}::numeric)::text AS t");
        let rows = query(&client, &sql, &[]).await.unwrap();
        assert_eq!(rows[0][0], rows[0][1], "{case}");
    }
    let sql = "SELECT '1 year 2 mons 3 days 04:05:06.5'::interval AS i, \
               '-1 day -00:01:30'::interval AS i2, \
               '10.1.2.3/24'::inet AS ip, '10.1.0.0/16'::cidr AS net, '::1'::inet AS v6, \
               '08:00:2b:01:02:03'::macaddr AS mac, '13:14:15+02'::timetz AS tz, \
               ROW(1, 'x')::pg_temp.pair AS p, 5::pg_temp.pos AS pos, \
               ARRAY[[1, 2], [3, 4]] AS grid, 'a'::\"char\" AS c, \
               '0001-01-01 BC'::date AS bc";
    let described = describe(&client, sql).await.unwrap();
    let rows = query(&client, &described.sql, &[]).await.unwrap();
    assert_eq!(rows[0][0], Value::String("P1Y2M3DT4H5M6.5S".into()));
    assert_eq!(rows[0][1], Value::String("P-1DT-1M-30S".into()));
    assert_eq!(rows[0][2], Value::String("10.1.2.3/24".into()));
    assert_eq!(rows[0][3], Value::String("10.1.0.0/16".into()));
    assert_eq!(rows[0][4], Value::String("::1".into()));
    assert_eq!(rows[0][5], Value::String("08:00:2b:01:02:03".into()));
    assert_eq!(rows[0][6], Value::String("13:14:15+02:00".into()));
    assert_eq!(
        rows[0][7],
        Value::Object(vec![
            ("a".into(), Value::I32(1)),
            ("b".into(), Value::String("x".into()))
        ])
    );
    assert_eq!(described.columns[7].field.r#type(), FieldType::Object);
    assert_eq!(rows[0][8], Value::I64(5));
    assert_eq!(
        rows[0][9],
        Value::Array(vec![
            Value::Array(vec![Value::I32(1), Value::I32(2)]),
            Value::Array(vec![Value::I32(3), Value::I32(4)])
        ])
    );
    assert_eq!(rows[0][10], Value::String("a".into()));
    assert_eq!(rows[0][11], Value::String("0001-01-01 BC".into()));
}

#[tokio::test]
async fn describing_refuses_what_it_cant_handle() {
    let Some(pg) = connect().await else { return };
    let problems = |sql: &'static str| {
        let pg = &pg;
        async move { pg.describe_sql(sql).await.unwrap_err().unwrap().join("\n") }
    };
    assert!(
        problems("SELECT '[1,2)'::int4range AS r")
            .await
            .contains("cast it")
    );
    assert!(
        problems("SELECT :x::interval AS i")
            .await
            .contains(":x::text::interval")
    );
    assert!(
        problems("SELECT * FROM no_such_table")
            .await
            .contains("42P01")
    );
    assert!(problems("SELECT $1").await.contains("positional"));
    let described = pg
        .describe_sql("SELECT :@event_id::text AS id, :a.b::int8 + :a.b AS twice")
        .await
        .unwrap();
    assert_eq!(described.params[0], ParamRef::Meta(Meta::EventId));
    assert_eq!(described.param_types[1], "int8");
    assert_eq!(
        described.sql,
        "SELECT $1::text AS id, $2::int8 + $2 AS twice"
    );
}

#[tokio::test]
async fn errors_say_whether_to_retry() {
    let Some(pg) = connect().await else { return };
    let client = pg.client().await.unwrap();
    client
        .batch_execute("CREATE TEMP TABLE u (id int4 PRIMARY KEY)")
        .await
        .unwrap();
    execute(
        &client,
        "INSERT INTO u VALUES ($1)",
        &[Param(Value::I32(1))],
    )
    .await
    .unwrap();
    let dup = execute(
        &client,
        "INSERT INTO u VALUES ($1)",
        &[Param(Value::I32(1))],
    )
    .await
    .unwrap_err();
    assert!(!dup.retryable && dup.message.contains("23505"), "{dup:?}");
    let bad = execute(
        &client,
        "INSERT INTO u VALUES ($1)",
        &[Param(Value::String("x".into()))],
    )
    .await
    .unwrap_err();
    assert!(!bad.retryable, "{bad:?}");
    let slow = execute(
        &client,
        "SET statement_timeout = 50; SELECT pg_sleep(1)",
        &[],
    )
    .await;
    // Several statements can't be prepared: refused as such.
    assert!(slow.is_err());
    client
        .batch_execute("SET statement_timeout = 50")
        .await
        .unwrap();
    let timeout = query(&client, "SELECT pg_sleep(1)", &[]).await.unwrap_err();
    assert!(
        timeout.retryable && timeout.message.contains("57014"),
        "{timeout:?}"
    );

    let mut gone = test_config().unwrap();
    gone.url = "postgres://nobody@127.0.0.1:1/none".into();
    gone.connect_timeout_ms = Some(500);
    let err = Postgres::connect(&gone, &Credentials::default())
        .await
        .err()
        .unwrap();
    assert!(err.retryable, "{err:?}");
}

#[tokio::test]
async fn notifications_are_heard() {
    let Some(config) = test_config() else { return };
    let pg = Postgres::connect(&config, &Credentials::default())
        .await
        .unwrap();
    let channel = format!("flwrs test {}", std::process::id());
    let mut listener = pg.listen(std::slice::from_ref(&channel)).await.unwrap();
    let client = pg.client().await.unwrap();
    for payload in ["one", "two"] {
        execute(
            &client,
            "SELECT pg_notify($1, $2)",
            &[
                Param(Value::String(channel.clone())),
                Param(Value::String(payload.into())),
            ],
        )
        .await
        .unwrap();
    }
    for payload in ["one", "two"] {
        let n = tokio::time::timeout(std::time::Duration::from_secs(10), listener.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (n.channel.as_str(), n.payload.as_str()),
            (channel.as_str(), payload)
        );
    }
}

/// Behind a pooler the plugin keeps the statement timeout itself: a
/// statement cut off is cancelled on the server, and the next one gets a
/// connection that works.
#[tokio::test(flavor = "multi_thread")]
async fn a_pooled_statement_is_cancelled_in_time() {
    let Some(config) = test_config() else {
        return;
    };
    let pg = Postgres::connect(
        &PostgresConfig {
            pooler: true,
            statement_timeout_ms: Some(300),
            max_connections: Some(1),
            ..config
        },
        &Credentials::default(),
    )
    .await
    .unwrap();
    let mark = super::super::testing::test_name();
    let started = std::time::Instant::now();
    let e = pg
        .query(&format!("SELECT pg_sleep(20), '{mark}'"), &[])
        .await
        .unwrap_err();
    assert!(e.retryable, "{e}");
    assert!(e.message.contains("statement_timeout_ms"), "{e}");
    assert!(started.elapsed() < Duration::from_secs(2));
    // Gone on the server, well before it would have ended.
    let running = format!(
        "SELECT count(*) FROM pg_stat_activity WHERE state = 'active' AND query LIKE '%{mark}%' AND pid <> pg_backend_pid()"
    );
    loop {
        if pg.query(&running, &[]).await.unwrap()[0][0] == Value::I64(0) {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(5), "it runs on");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A batch: each statement its own time.
    pg.execute_all(
        "SELECT pg_sleep($1)",
        (0..4).map(|_| vec![Param(Value::F64(0.2))]).collect(),
    )
    .await
    .unwrap();
}

/// What only the server itself can do.
#[test]
fn a_pooler_needs_a_direct_url_for_sessions() {
    let mut config = PostgresConfig {
        url: "postgres://a@pooler/db".into(),
        pooler: true,
        ..Default::default()
    };
    assert_eq!(config.direct(), None);
    config.direct_url = Some("postgres://a@db/db".into());
    let direct = config.direct().unwrap();
    assert_eq!(direct.url, "postgres://a@db/db");
    assert!(!direct.pooler);
    // A search path would reach the pooler's other clients.
    config.url.push_str("?options=-csearch_path%3Da");
    let problems = super::super::ConnectionConfig::Postgres(config.clone()).check();
    assert!(problems[0].contains("no options"), "{problems:?}");
    config.url = "postgres://a@pooler/db".into();
    config.pooler = false;
    assert_eq!(config.direct().unwrap().url, "postgres://a@pooler/db");
    let problems = super::super::ConnectionConfig::Postgres(config).check();
    assert!(problems[0].contains("only with pooler"), "{problems:?}");
}

/// Through PgBouncer (`FLWRS_TEST_POSTGRES_DIRECT` set): without the
/// setting, an error that names it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pooler_not_named_is_explained() {
    let Some(config) = test_config().filter(|c| c.pooler) else {
        eprintln!("FLWRS_TEST_POSTGRES_DIRECT isn't set: skipped");
        return;
    };
    let e = Postgres::connect(
        &PostgresConfig {
            pooler: false,
            direct_url: None,
            ..config
        },
        &Credentials::default(),
    )
    .await
    .err()
    .unwrap();
    assert!(!e.retryable, "{e}");
    assert!(e.message.contains("pooler setting"), "{e}");
}

/// Many clients at once, more than the pooler has server connections
/// (through PgBouncer; plain connections without it): nothing the plugins
/// do keeps one to itself.
#[tokio::test(flavor = "multi_thread")]
async fn clients_share_a_poolers_connections() {
    let Some(config) = test_config() else {
        return;
    };
    let clients: Vec<Postgres> = (0..12)
        .map(|_| Postgres::new(&config, &Credentials::default()).unwrap())
        .collect();
    for round in 0..3 {
        let started = std::time::Instant::now();
        futures_util::future::join_all(clients.iter().enumerate().map(|(i, pg)| async move {
            let params = [Param(Value::I64(i as i64))];
            let rows = pg.query("SELECT $1::int8", &params).await.unwrap();
            assert_eq!(rows[0][0], Value::I64(i as i64));
            let batch = (0..2).map(|n| vec![Param(Value::I64(n))]).collect();
            pg.execute_all("SELECT $1::int8", batch).await.unwrap();
        }))
        .await;
        assert!(started.elapsed() < Duration::from_secs(5), "round {round}");
    }
}
