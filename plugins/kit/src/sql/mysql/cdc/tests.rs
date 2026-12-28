use super::*;
use crate::sql::Credentials;
use crate::sql::mysql::test_configs;

#[test]
fn truncations() {
    assert_eq!(
        truncated("TRUNCATE TABLE `a`.`b`", "d"),
        Some(("a".into(), "b".into()))
    );
    assert_eq!(
        truncated(" /* x */ truncate t", "d"),
        Some(("d".into(), "t".into()))
    );
    assert_eq!(
        truncated("TRUNCATE `we``ird` ", "d"),
        Some(("d".into(), "we`ird".into()))
    );
    assert_eq!(truncated("truncated_log_cleanup()", "d"), None);
    assert_eq!(truncated("ALTER TABLE t ADD x INT", "d"), None);
}

#[test]
fn enum_values() {
    assert_eq!(quoted_values("enum('a','b''c','d,e')"), ["a", "b'c", "d,e"]);
    assert_eq!(quoted_values("set('x')"), ["x"]);
    assert_eq!(unquote("`a`.`b``c`"), ["a", "b`c"]);
}

/// A replica id of its own per test (servers drop a replica whose id
/// another one takes).
fn server_id() -> u32 {
    100_000 + (ulid::Ulid::generate().random() % 1_000_000) as u32
}

/// Items from `from` until `want` changes came (and the commit after the
/// last), or 20 s.
async fn collect(
    my: &Mysql,
    tables: &[String],
    from: &Position,
    want: usize,
) -> (Vec<Change>, Vec<Position>) {
    collect_by(my, tables, from, want, false).await
}

/// [`collect`], starting by GTID with `by_gtid`.
async fn collect_by(
    my: &Mysql,
    tables: &[String],
    from: &Position,
    want: usize,
    by_gtid: bool,
) -> (Vec<Change>, Vec<Position>) {
    let mut stream = my
        .binlog(server_id(), from, Duration::from_secs(1), by_gtid)
        .await
        .unwrap();
    let mut decoder = Decoder::new(my, tables, from).unwrap();
    decoder.follow(&stream);
    let mut changes = vec![];
    let mut commits = vec![];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while changes.len() < want || decoder.in_transaction() {
        let event = tokio::time::timeout_at(deadline, stream.next())
            .await
            .unwrap_or_else(|_| panic!("only {} changes: {changes:#?}", changes.len()))
            .unwrap()
            .expect("the stream goes on");
        for item in decoder.decode(event, my).await.unwrap() {
            match item {
                Item::Change(c) => changes.push(*c),
                Item::Commit { position } => {
                    if !changes.is_empty() {
                        commits.push(position)
                    }
                }
            }
        }
    }
    stream.close().await;
    (changes, commits)
}

fn get<'a>(row: &'a Option<Vec<(String, Value)>>, name: &str) -> &'a Value {
    &row.as_ref()
        .unwrap()
        .iter()
        .find(|(n, _)| n == name)
        .unwrap()
        .1
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_changes() {
    for (server, config, _drop) in test_configs().await {
        let config = config.direct().unwrap();
        let my = Mysql::connect(&config, &Credentials::default())
            .await
            .unwrap();
        let (problems, _) = check_server(&my).await.unwrap();
        assert!(problems.is_empty(), "{server}: {problems:?}");
        for sql in [
            "CREATE TABLE t (id INT UNSIGNED PRIMARY KEY, small TINYINT UNSIGNED, flag BOOL, \
             amount DECIMAL(10,2), at TIMESTAMP(3) NULL, day DATE, y YEAR, \
             kind ENUM('a','b','c'), tags SET('x','y','z'), doc JSON, name VARCHAR(20), raw VARBINARY(4))",
            "CREATE TABLE other (id INT PRIMARY KEY)",
        ] {
            my.execute(sql, vec![]).await.unwrap();
        }
        let tables = vec!["t".to_string()];
        let described = tables_of(&my, &tables).await;
        assert_eq!(described[0].columns.len(), 12, "{server}");
        let start = current_position(&my).await.unwrap();
        for sql in [
            "INSERT INTO t VALUES (1, 250, TRUE, 12.50, '2026-01-02 03:04:05.678', '2026-01-02', 2026, 'b', 'x,z', '{\"k\": [1, 2]}', 'héllo', X'00FF')",
            "INSERT INTO other VALUES (1)",
            "UPDATE t SET name = 'bye', small = 1 WHERE id = 1",
            "DELETE FROM t WHERE id = 1",
            "INSERT INTO t (id) VALUES (2)",
            "TRUNCATE TABLE t",
        ] {
            my.execute(sql, vec![]).await.unwrap();
        }
        let (changes, commits) = collect(&my, &tables, &start, 5).await;
        let ops: Vec<Op> = changes.iter().map(|c| c.op).collect();
        assert_eq!(
            ops,
            [Op::Insert, Op::Update, Op::Delete, Op::Insert, Op::Truncate],
            "{server}"
        );
        let insert = &changes[0];
        assert_eq!(insert.problems, Vec::<String>::new(), "{server}");
        assert_eq!(insert.table, "t");
        assert_eq!(insert.schema, my.db_name().unwrap());
        assert!(insert.xid != 0, "{server}");
        assert_eq!(get(&insert.new, "id"), &Value::U32(1), "{server}");
        assert_eq!(get(&insert.new, "small"), &Value::U32(250), "{server}");
        assert_eq!(get(&insert.new, "flag"), &Value::Bool(true), "{server}");
        assert_eq!(get(&insert.new, "amount"), &Value::String("12.50".into()));
        assert_eq!(
            get(&insert.new, "at"),
            &Value::DateTime(pbjson_types::Timestamp {
                seconds: 1_767_323_045,
                nanos: 678_000_000
            }),
            "{server}"
        );
        assert_eq!(get(&insert.new, "day"), &Value::String("2026-01-02".into()));
        assert_eq!(get(&insert.new, "y"), &Value::I32(2026), "{server}");
        assert_eq!(get(&insert.new, "kind"), &Value::String("b".into()));
        assert_eq!(get(&insert.new, "tags"), &Value::String("x,z".into()));
        let Value::String(doc) = get(&insert.new, "doc") else {
            panic!("{server}: {:?}", get(&insert.new, "doc"))
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(doc).unwrap(),
            serde_json::json!({"k": [1, 2]})
        );
        assert_eq!(get(&insert.new, "name"), &Value::String("héllo".into()));
        assert_eq!(get(&insert.new, "raw"), &Value::Bytes(vec![0, 255]));
        let update = &changes[1];
        assert_eq!(get(&update.old, "name"), &Value::String("héllo".into()));
        assert_eq!(get(&update.new, "name"), &Value::String("bye".into()));
        assert_eq!(get(&update.new, "small"), &Value::U32(1));
        assert!(update.unchanged.is_empty(), "{server}");
        assert_eq!(changes[2].new, None);
        assert_eq!(get(&changes[2].old, "id"), &Value::U32(1));
        assert_eq!(get(&changes[3].new, "kind"), &Value::Null);
        assert_eq!(changes[4].xid, 0);
        // From the first commit on: only what came after it.
        let (again, _) = collect(&my, &tables, &commits[0], 4).await;
        assert_eq!(again[0].op, Op::Update, "{server}");
        assert_eq!(again, changes[1..]);
        // The same by GTID, where the server has them.
        if has_gtids(&my).await.unwrap() {
            let gtid = commits[0].gtid.clone().expect("a GTID position");
            assert!(!gtid.is_empty(), "{server}");
            assert_ne!(commits[0].gtid, commits[1].gtid, "{server}");
            let (by_gtid, _) = collect_by(&my, &tables, &commits[0], 4, true).await;
            // Positions by file and offset: the GTID sets may differ, as
            // other sessions' transactions (other tests') that were still
            // committing when the first stream passed reach this one.
            let rows = |c: &[Change]| {
                c.iter()
                    .map(|c| {
                        let at = (c.commit.file.clone(), c.commit.pos);
                        (c.op, c.new.clone(), c.old.clone(), at)
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(rows(&by_gtid), rows(&changes[1..]), "{server}");
        }
    }
}

async fn tables_of(my: &Mysql, names: &[String]) -> Vec<TableColumns> {
    match tables(my, names).await {
        Ok(t) => t,
        Err(Ok(p)) => panic!("{p:?}"),
        Err(Err(e)) => panic!("{e}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn refuses_unknown_tables() {
    for (server, config, _drop) in test_configs().await {
        let config = config.direct().unwrap();
        let my = Mysql::connect(&config, &Credentials::default())
            .await
            .unwrap();
        let Err(Ok(problems)) = tables(&my, &["nope".into(), "a.b.c".into()]).await else {
            panic!("{server}")
        };
        let all = problems.join("\n");
        assert!(
            all.contains("nope") && all.contains("doesn't exist"),
            "{all}"
        );
        assert!(all.contains("a.b.c"), "{all}");
    }
}

/// MySQL's partial JSON updates come as the whole new document (the diffs
/// applied to the full before image).
#[tokio::test(flavor = "multi_thread")]
async fn partial_json_updates() {
    for (server, config, _drop) in test_configs().await {
        let config = config.direct().unwrap();
        let my = Mysql::connect(&config, &Credentials::default())
            .await
            .unwrap();
        if my.is_mariadb() == Some(true) {
            continue; // MariaDB has no partial JSON.
        }
        my.execute("CREATE TABLE j (id INT PRIMARY KEY, doc JSON)", vec![])
            .await
            .unwrap();
        my.execute(
            r#"INSERT INTO j VALUES (1, '{"a": [1, 2, 3], "b": {"c": "x"}, "gone": 0}')"#,
            vec![],
        )
        .await
        .unwrap();
        let from = current_position(&my).await.unwrap();
        let mut conn = my.conn().await.unwrap();
        conn.query_drop("SET SESSION binlog_row_value_options = 'PARTIAL_JSON'")
            .await
            .unwrap();
        conn.query_drop(
            r#"UPDATE j SET doc = JSON_REMOVE(JSON_SET(JSON_REPLACE(doc, '$.b.c', 'y'), '$.a[1]', 20, '$.b."new key"', true), '$.gone')"#,
        )
        .await
        .unwrap();
        drop(conn);
        let (changes, _) = collect(&my, &["j".to_string()], &from, 1).await;
        let c = &changes[0];
        assert!(c.problems.is_empty(), "{server}: {:?}", c.problems);
        let Value::String(doc) = get(&c.new, "doc") else {
            panic!("{server}: {:?}", c.new)
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(doc).unwrap(),
            serde_json::json!({"a": [1, 20, 3], "b": {"c": "y", "new key": true}}),
            "{server}"
        );
    }
}
