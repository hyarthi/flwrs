//! Against a PostgreSQL server with `wal_level = logical`
//! (`FLWRS_TEST_POSTGRES`; skipped without one).

use super::*;
use crate::sql::postgres::test_config;
use serde_json::json;

/// A schema with a table, a publication and a slot of its own; all
/// dropped by [`Db::drop`].
struct Db {
    pg: Postgres,
    config: PostgresConfig,
    schema: String,
    /// Drops the slot, publication and schema if the test ends early.
    _cleanup: crate::sql::testing::Cleanup,
}

impl Db {
    async fn new() -> Option<Db> {
        let config = test_config()?.direct().unwrap();
        let pg = Postgres::connect(&config, &Credentials::default())
            .await
            .unwrap();
        let schema = crate::sql::testing::test_name();
        let db = Db {
            pg,
            _cleanup: crate::sql::postgres::drop_later(&config, &schema),
            config,
            schema,
        };
        db.exec(
            "CREATE SCHEMA $s; \
             CREATE TYPE $s.mood AS ENUM ('ok', 'sad'); \
             CREATE TABLE $s.t (id int8 PRIMARY KEY, v text, n numeric, j jsonb, m $s.mood, at timestamptz, b bytea, big text)",
        )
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

    fn name(&self) -> String {
        self.schema.clone()
    }

    async fn drop(self) {
        drop_slot(&self.pg, &self.name(), Duration::from_secs(10))
            .await
            .unwrap();
        self.exec("DROP PUBLICATION IF EXISTS $s; DROP SCHEMA $s CASCADE")
            .await;
    }
}

/// Changes until `n` commits were seen.
async fn collect(
    stream: &mut Stream,
    decoder: &mut Decoder,
    pg: &Postgres,
    commits: usize,
) -> Vec<Item> {
    let mut items = vec![];
    let mut seen = 0;
    while seen < commits {
        let frame = tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .expect("a change in time")
            .unwrap();
        if let Frame::Data { lsn, data } = frame {
            for item in decoder.decode(lsn, data, pg).await.unwrap() {
                if matches!(item, Item::Commit { .. }) {
                    seen += 1;
                }
                items.push(item);
            }
        }
    }
    items
}

fn json_of(row: &Option<Vec<(String, Value)>>) -> serde_json::Value {
    match row {
        None => serde_json::Value::Null,
        Some(r) => flwrs_types::json::to_json(&Value::Object(r.clone())).unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_changes_and_resumes_after_the_confirmed_position() {
    let Some(db) = Db::new().await else { return };
    assert!(check_server(&db.pg).await.unwrap().is_empty());
    let name = db.name();
    let table = format!("{name}.t");
    // Before the publication exists: the listed tables.
    let described = tables(&db.pg, &name, std::slice::from_ref(&table))
        .await
        .unwrap();
    assert_eq!(described[0].table, "t");
    assert_eq!(
        described[0]
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["id", "v", "n", "j", "m", "at", "b", "big"]
    );
    let notes = prepare(&db.pg, &name, &name, std::slice::from_ref(&table))
        .await
        .unwrap();
    assert_eq!(notes.len(), 2, "{notes:?}");
    // Made already: nothing more to do.
    assert!(prepare(&db.pg, &name, &name, &[]).await.unwrap().is_empty());
    assert_eq!(tables(&db.pg, &name, &[]).await.unwrap(), described);

    let replication = Replication::new(&db.config, &Credentials::default()).unwrap();
    let mut stream = replication.start(&name, &name).await.unwrap();
    let mut decoder = Decoder::default();
    db.exec(
        "INSERT INTO $s.t VALUES (1, 'a', 1.50, '{\"k\": 1}', 'sad', '2026-01-02T03:04:05Z', '\\x0102', (SELECT string_agg(md5(i::text), '') FROM generate_series(1, 300) i)); \
         UPDATE $s.t SET v = 'b'; \
         DELETE FROM $s.t; \
         TRUNCATE $s.t"
    )
    .await;
    // One simple query: one transaction.
    let items = collect(&mut stream, &mut decoder, &db.pg, 1).await;
    let changes: Vec<&Change> = items
        .iter()
        .filter_map(|i| match i {
            Item::Change(c) => Some(c),
            _ => None,
        })
        .collect();
    assert!(
        matches!(&items[0], Item::Relation { table, columns, .. } if table == "t" && columns.len() == 8)
    );
    assert_eq!(
        changes.iter().map(|c| c.op).collect::<Vec<_>>(),
        [Op::Insert, Op::Update, Op::Delete, Op::Truncate]
    );
    let insert = changes[0];
    assert_eq!(
        (insert.schema.as_str(), insert.table.as_str()),
        (name.as_str(), "t")
    );
    assert!(insert.problems.is_empty(), "{:?}", insert.problems);
    let new = json_of(&insert.new);
    assert_eq!(new["id"], 1);
    assert_eq!(new["n"], "1.50");
    assert_eq!(new["j"], r#"{"k": 1}"#);
    assert_eq!(new["m"], "sad");
    assert_eq!(new["at"], "2026-01-02T03:04:05Z");
    assert_eq!(new["b"], "AQI=");
    assert_eq!(insert.old, None);
    // The update didn't touch the TOASTed column: not sent.
    let update = changes[1];
    assert_eq!(json_of(&update.new)["v"], "b");
    assert_eq!(update.unchanged, ["big"]);
    // A delete has the key (the default replica identity).
    let delete = changes[2];
    assert_eq!(
        json_of(&delete.old),
        json!({"id": 1, "v": null, "n": null, "j": null, "m": null, "at": null, "b": null, "big": null})
    );
    assert_eq!(insert.commit_lsn, update.commit_lsn);
    assert!(insert.lsn < update.lsn && update.lsn <= insert.commit_lsn);

    // Confirmed up to the last commit; a new stream starts after it.
    let Some(Item::Commit { end_lsn }) = items.last() else {
        panic!()
    };
    stream.confirm(*end_lsn);
    stream.close().await;
    db.exec("INSERT INTO $s.t (id) VALUES (2)").await;
    let mut stream = replication.start(&name, &name).await.unwrap();
    let mut decoder = Decoder::default();
    let items = collect(&mut stream, &mut decoder, &db.pg, 1).await;
    let ids: Vec<serde_json::Value> = items
        .iter()
        .filter_map(|i| match i {
            Item::Change(c) => Some(json_of(&c.new)["id"].clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, [json!(2)]);
    // Not confirmed: sent again to the next stream.
    drop(stream);
    let mut stream = replication.start(&name, &name).await.unwrap();
    let items = collect(&mut stream, &mut Decoder::default(), &db.pg, 1).await;
    assert!(
        items
            .iter()
            .any(|i| matches!(i, Item::Change(c) if json_of(&c.new)["id"] == 2))
    );
    drop(stream);
    db.drop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn refuses_what_does_not_fit() {
    let Some(db) = Db::new().await else { return };
    let name = db.name();
    let problems = tables(&db.pg, &name, &[]).await.unwrap_err().unwrap();
    assert!(problems[0].contains("doesn't exist"), "{problems:?}");
    let problems = tables(&db.pg, &name, &[format!("{name}.nope")])
        .await
        .unwrap_err()
        .unwrap();
    assert!(problems[0].contains("nope"), "{problems:?}");
    assert!(check_name("slot", "Bad-Name").is_err());
    // A slot that's held can't be streamed twice.
    prepare(&db.pg, &name, &name, &[format!("{name}.t")])
        .await
        .unwrap();
    let replication = Replication::new(&db.config, &Credentials::default()).unwrap();
    let first = replication.start(&name, &name).await.unwrap();
    let e = match replication.start(&name, &name).await {
        Err(e) => e,
        Ok(mut s) => s.next().await.unwrap_err(),
    };
    assert!(e.retryable && e.message.contains("active"), "{e}");
    drop(first);
    db.drop().await;
}

#[test]
fn lsns_as_postgres_writes_them() {
    assert_eq!(lsn_text(0x16_B374_D848), "16/B374D848");
    assert_eq!(lsn_text(0), "0/0");
}

/// Over TLS (`FLWRS_TEST_POSTGRES_CA`: the server certificate's CA, PEM;
/// skipped without it): streamed with the CA, refused without it.
#[tokio::test(flavor = "multi_thread")]
async fn streams_over_tls() {
    let Some(db) = Db::new().await else { return };
    let Some(ca) = std::env::var_os("FLWRS_TEST_POSTGRES_CA") else {
        db.drop().await;
        return;
    };
    let name = db.name();
    prepare(&db.pg, &name, &name, &[format!("{name}.t")])
        .await
        .unwrap();
    let config = PostgresConfig {
        tls: super::super::super::TlsMode::VerifyFull,
        ..db.config.clone()
    };
    let refused = Replication::new(&config, &Credentials::default())
        .unwrap()
        .start(&name, &name)
        .await
        .err()
        .expect("the public roots don't know the test server");
    assert!(!refused.message.is_empty());
    let credentials = Credentials {
        ca: Some(std::fs::read(ca).unwrap()),
        ..Default::default()
    };
    let mut stream = Replication::new(&config, &credentials)
        .unwrap()
        .start(&name, &name)
        .await
        .unwrap();
    db.exec("INSERT INTO $s.t (id) VALUES (7)").await;
    let items = collect(&mut stream, &mut Decoder::default(), &db.pg, 1).await;
    assert!(
        items
            .iter()
            .any(|i| matches!(i, Item::Change(c) if json_of(&c.new)["id"] == 7))
    );
    drop(stream);
    db.drop().await;
}
