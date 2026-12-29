//! A `database` backend on every server the test variables name.

use super::*;
use crate::sql::testing::{Cleanup, test_name};
use crate::state::{Limits, Usage};

fn rules() -> Rules {
    Rules {
        limits: Limits {
            max_keys: 100,
            max_bytes: 1 << 20,
        },
        outbox_window: 10,
        outbox_oldest: i64::MIN,
    }
}

fn now() -> i64 {
    1_000_000
}

/// Databases to keep state in: (label, config, its clean-ups).
async fn configs() -> Vec<(String, DatabaseConfig, Vec<Cleanup>)> {
    let mut out = vec![];
    #[cfg(feature = "node-state-postgres")]
    if let Some(pg) = crate::sql::postgres::test_config() {
        let schema = test_name();
        let cleanup = crate::sql::postgres::drop_later(&pg, &schema);
        out.push((
            "postgres".into(),
            DatabaseConfig {
                connection: ConnectionConfig::Postgres(pg),
                schema,
                create_schema: true,
                name: None,
            },
            vec![cleanup],
        ));
    }
    #[cfg(feature = "node-state-mysql")]
    for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
        let Ok(url) = std::env::var(var) else {
            continue;
        };
        let (my, db) = crate::sql::mysql::test_database(&url).await;
        let schema = test_name();
        let cleanup = crate::sql::mysql::drop_later(&url, &schema);
        out.push((
            var.into(),
            DatabaseConfig {
                connection: ConnectionConfig::Mysql(my),
                schema,
                create_schema: true,
                name: None,
            },
            vec![cleanup, db],
        ));
    }
    out
}

fn put(key: &str, value: &str) -> Commit {
    let mut c = Commit::default();
    c.changes
        .insert(key.into(), Some((value.as_bytes().to_vec(), None)));
    c
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_keeps_a_nodes_state_apart() {
    for (name, config, _cleanup) in configs().await {
        let credentials = Credentials::default();
        let a = NodeStore::database(&config, &credentials, "node-a").unwrap();
        let b = NodeStore::database(&config, &credentials, "node-b").unwrap();
        let mut first = put("count", "1");
        first.outbox = Some(("event-1".into(), b"out".to_vec()));
        assert_eq!(
            a.commit(&first, &rules(), now()).await.unwrap(),
            Committed::Applied(Usage { keys: 1, bytes: 6 }),
            "{name}"
        );
        // The same event again: not applied.
        let again = Commit {
            outbox: Some(("event-1".into(), b"other".to_vec())),
            ..put("count", "2")
        };
        assert_eq!(
            a.commit(&again, &rules(), now()).await.unwrap(),
            Committed::AlreadyApplied(b"out".to_vec()),
            "{name}"
        );
        assert_eq!(
            a.get(&["count".into()], now()).await.unwrap(),
            [("count".to_string(), b"1".to_vec())],
            "{name}"
        );
        assert_eq!(
            a.outbox("event-1", i64::MIN).await.unwrap(),
            Some(b"out".to_vec())
        );
        // Another node's tables are its own.
        assert!(
            b.get(&["count".into()], now()).await.unwrap().is_empty(),
            "{name}"
        );
        b.commit(&put("z", "1"), &rules(), now()).await.unwrap();
        b.commit(&put("a", "1"), &rules(), now()).await.unwrap();
        let (page, more) = b.scan("", "", 1, now()).await.unwrap();
        assert_eq!(page, [("a".to_string(), b"1".to_vec())], "{name}");
        assert!(more);
        // A second handle on the same node (a restart) sees what was kept.
        let a2 = NodeStore::database(&config, &credentials, "node-a").unwrap();
        assert_eq!(a2.get(&["count".into()], now()).await.unwrap().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_schema_is_a_problem_when_it_may_not_be_made() {
    for (name, mut config, _cleanup) in configs().await {
        let credentials = Credentials::default();
        assert!(preflight(&config, &credentials).await.is_empty(), "{name}");
        config.create_schema = false;
        let problems = preflight(&config, &credentials).await;
        assert_eq!(problems.len(), 1, "{name}");
        assert!(!problems[0].retryable);
        assert!(problems[0].message.contains("doesn't exist"), "{name}");
        // Once made, it passes.
        let made = NodeStore::database(
            &DatabaseConfig {
                create_schema: true,
                ..config.clone()
            },
            &credentials,
            "n",
        )
        .unwrap();
        made.get(&["k".into()], now()).await.unwrap();
        assert!(preflight(&config, &credentials).await.is_empty(), "{name}");
    }
}

#[test]
fn settings_are_checked() {
    // An absolute path is another one on Windows.
    let path = std::env::temp_dir().join("x.db");
    let config: DatabaseConfig = serde_json::from_value(serde_json::json!({
        "connection": {"type": "sqlite", "path": path},
        "schema": "",
        "name": "Bad Name"
    }))
    .unwrap();
    let problems = config.check();
    assert_eq!(problems.len(), 3, "{problems:?}");
    assert!(config.create_schema);
}

#[test]
fn preflight_reads_the_launch_args() {
    use serde_json::json;
    assert!(preflight_args(&json!({})).is_empty());
    assert!(preflight_args(&json!({"state": {"backend": "server"}})).is_empty());
    let p = preflight_args(&json!({"state": {"backend": "database"}}));
    assert!(
        p[0].message.contains("state.database") && !p[0].retryable,
        "{p:?}"
    );
    let p = preflight_args(&json!({"state": {"backend": "nope"}}));
    assert!(p[0].message.contains("state.backend"), "{p:?}");
    let p = preflight_args(&json!({"state": {"backend": "database", "database": {
        "connection": {"type": "postgres", "url": "postgres://u@h/db"}, "schema": "s"}},
        "state_tls_ca": "/nowhere/ca.pem"}));
    assert!(p[0].message.contains("state_tls_ca"), "{p:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn preflight_finds_a_missing_schema_from_the_launch_args() {
    for (name, config, _cleanup) in configs().await {
        let args = serde_json::json!({"state": {"backend": "database", "database": {
            "connection": config.connection, "schema": config.schema, "create_schema": false}}});
        let p = tokio::task::spawn_blocking(move || preflight_args(&args))
            .await
            .unwrap();
        assert!(
            p.len() == 1 && p[0].message.contains("doesn't exist"),
            "{name}: {p:?}"
        );
    }
}
