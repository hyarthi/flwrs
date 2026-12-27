//! What every state backend does alike: run on SQLite always, and on the
//! servers `FLWRS_TEST_POSTGRES`, `FLWRS_TEST_MYSQL` and `FLWRS_TEST_MARIADB`
//! name.

use super::*;
use flwrs_core::testing::Cleanup;
use flwrs_plugin_kit::state::Usage;

#[cfg(any(feature = "postgres", feature = "mysql"))]
const PLUGINS: [&str; 2] = ["counter", "file-source"];

/// Every backend the environment offers, each in a fresh place, with what
/// drops it afterwards.
async fn backends() -> Vec<(String, Arc<dyn StateStore>, Cleanup, tempfile::TempDir)> {
    let mut out: Vec<(String, Arc<dyn StateStore>, Cleanup, tempfile::TempDir)> = Vec::new();
    let dir = tempfile::tempdir().unwrap();
    out.push((
        "sqlite".into(),
        Arc::new(sqlite::SqliteState::new(dir.path().join("state"))),
        Cleanup::none(),
        dir,
    ));
    #[cfg(feature = "postgres")]
    if let Some(store) = flwrs_core::postgres::test_store() {
        let prefix = flwrs_core::testing::test_name();
        let mut cleanup = flwrs_core::postgres::drop_schema_later(&store, &prefix);
        for plugin in PLUGINS {
            cleanup = cleanup.and(flwrs_core::postgres::drop_schema_later(
                &store,
                &schema_name(&prefix, plugin),
            ));
        }
        out.push((
            "postgres".into(),
            Arc::new(postgres::PostgresState::new(store, &prefix).unwrap()),
            cleanup,
            tempfile::tempdir().unwrap(),
        ));
    }
    #[cfg(feature = "mysql")]
    for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
        if let Some(store) = flwrs_core::mysql::test_store_from(var) {
            let prefix = flwrs_core::testing::test_name();
            let mut cleanup = flwrs_core::mysql::drop_database_later(&store, &prefix);
            for plugin in PLUGINS {
                cleanup = cleanup.and(flwrs_core::mysql::drop_database_later(
                    &store,
                    &schema_name(&prefix, plugin),
                ));
            }
            out.push((
                var.to_lowercase(),
                Arc::new(mysql::MysqlState::new(store, &prefix).unwrap()),
                cleanup,
                tempfile::tempdir().unwrap(),
            ));
        }
    }
    out
}

fn node(plugin: &str, scene: &str, node: &str) -> NodeKey {
    NodeKey {
        plugin_id: plugin.into(),
        scene_id: scene.into(),
        node_id: node.into(),
    }
}

const LIMITS: Limits = Limits {
    max_keys: 1000,
    max_bytes: 1 << 20,
};

fn rules() -> Rules {
    Rules {
        limits: LIMITS,
        outbox_window: 100,
        outbox_oldest: i64::MIN,
    }
}

fn puts(entries: &[(&str, &str)]) -> Commit {
    Commit {
        changes: entries
            .iter()
            .map(|(k, v)| (k.to_string(), Some((v.as_bytes().to_vec(), None))))
            .collect(),
        outbox: None,
    }
}

fn text(entries: Vec<(String, Vec<u8>)>) -> Vec<(String, String)> {
    entries
        .into_iter()
        .map(|(k, v)| (k, String::from_utf8(v).unwrap()))
        .collect()
}

async fn applied(
    store: &dyn StateStore,
    node: &NodeKey,
    fence: Option<Fence>,
    commit: &Commit,
    rules: &Rules,
) -> Usage {
    match store
        .commit(node, fence, commit, rules, now_ms())
        .await
        .unwrap()
    {
        Committed::Applied(usage) => usage,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn keys_are_kept_read_and_scanned_in_byte_order() {
    for (name, store, _cleanup, _dir) in backends().await {
        let a = node("counter", "s1", "n1");
        let usage = applied(
            &*store,
            &a,
            None,
            &puts(&[("b", "2"), ("a", "1"), ("é", "3"), ("B", "0")]),
            &rules(),
        )
        .await;
        assert_eq!(usage.keys, 4, "{name}");
        assert_eq!(usage.bytes, 2 + 2 + 3 + 2, "{name}");
        // Another node of the same plugin sees nothing of it.
        let other = node("counter", "s1", "n2");
        assert!(
            store
                .get(&other, &["a".into()], now_ms())
                .await
                .unwrap()
                .is_empty()
        );
        let got = store
            .get(&a, &["a".into(), "zz".into(), "é".into()], now_ms())
            .await
            .unwrap();
        assert_eq!(
            text(got),
            [("a".into(), "1".into()), ("é".into(), "3".into())],
            "{name}"
        );
        let (page, more) = store.scan(&a, "", "", 3, now_ms()).await.unwrap();
        assert!(more, "{name}");
        let keys: Vec<String> = page.into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["B", "a", "b"], "{name}: byte order");
        let (page, more) = store.scan(&a, "b", "", 10, now_ms()).await.unwrap();
        assert!(!more);
        assert_eq!(page.len(), 2, "{name}: b, é");
        let (page, _) = store.scan(&a, "a", "b", 10, now_ms()).await.unwrap();
        assert_eq!(text(page), [("a".into(), "1".into())], "{name}");
        // Deletes and overwrites keep the totals.
        let mut commit = puts(&[("a", "111")]);
        commit.changes.insert("b".into(), None);
        let usage = applied(&*store, &a, None, &commit, &rules()).await;
        assert_eq!(usage.keys, 3, "{name}");
        assert_eq!(usage.bytes, 4 + 3 + 2, "{name}");
        assert!(
            store
                .get(&a, &["b".into()], now_ms())
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn expired_keys_are_gone_and_swept() {
    for (name, store, _cleanup, _dir) in backends().await {
        let a = node("counter", "s1", "n1");
        let mut commit = puts(&[("keep", "1")]);
        commit
            .changes
            .insert("old".into(), Some((b"x".to_vec(), Some(now_ms() - 1))));
        commit.changes.insert(
            "later".into(),
            Some((b"y".to_vec(), Some(now_ms() + 600_000))),
        );
        assert_eq!(applied(&*store, &a, None, &commit, &rules()).await.keys, 3);
        let got = store
            .get(&a, &["old".into(), "later".into()], now_ms())
            .await
            .unwrap();
        assert_eq!(text(got), [("later".into(), "y".into())], "{name}");
        assert_eq!(store.sweep("counter", now_ms()).await.unwrap(), 1, "{name}");
        let usage = applied(&*store, &a, None, &Commit::default(), &rules()).await;
        assert_eq!(usage.keys, 2, "{name}");
        assert_eq!(usage.bytes, 4 + 1 + 5 + 1, "{name}");
    }
}

#[tokio::test]
async fn an_outbox_id_is_applied_once() {
    for (name, store, _cleanup, _dir) in backends().await {
        let a = node("counter", "s1", "n1");
        let mut first = puts(&[("count", "1")]);
        first.outbox = Some(("event-1".into(), b"out-1".to_vec()));
        applied(&*store, &a, None, &first, &rules()).await;
        let mut again = puts(&[("count", "2")]);
        again.outbox = Some(("event-1".into(), b"other".to_vec()));
        let outcome = store
            .commit(&a, None, &again, &rules(), now_ms())
            .await
            .unwrap();
        assert_eq!(
            outcome,
            Committed::AlreadyApplied(b"out-1".to_vec()),
            "{name}"
        );
        let got = store.get(&a, &["count".into()], now_ms()).await.unwrap();
        assert_eq!(
            text(got),
            [("count".into(), "1".into())],
            "{name}: not applied"
        );
        assert_eq!(
            store.outbox(&a, "event-1", i64::MIN).await.unwrap(),
            Some(b"out-1".to_vec())
        );
        // A small window keeps only the newest records.
        let small = Rules {
            outbox_window: 2,
            ..rules()
        };
        for i in 2..=4 {
            let c = Commit {
                outbox: Some((format!("event-{i}"), vec![])),
                ..Default::default()
            };
            applied(&*store, &a, None, &c, &small).await;
        }
        assert_eq!(
            store.outbox(&a, "event-1", i64::MIN).await.unwrap(),
            None,
            "{name}"
        );
        assert_eq!(
            store.outbox(&a, "event-2", i64::MIN).await.unwrap(),
            None,
            "{name}"
        );
        assert!(
            store
                .outbox(&a, "event-4", i64::MIN)
                .await
                .unwrap()
                .is_some()
        );
        // Too old for the plugin's age limit: not found.
        assert_eq!(
            store.outbox(&a, "event-4", now_ms() + 1000).await.unwrap(),
            None
        );
    }
}

#[tokio::test]
async fn limits_refuse_growth_only() {
    for (name, store, _cleanup, _dir) in backends().await {
        let a = node("counter", "s1", "n1");
        let tight = Rules {
            limits: Limits {
                max_keys: 2,
                max_bytes: 100,
            },
            ..rules()
        };
        applied(&*store, &a, None, &puts(&[("a", "1"), ("b", "2")]), &tight).await;
        let outcome = store
            .commit(&a, None, &puts(&[("c", "3")]), &tight, now_ms())
            .await
            .unwrap();
        assert!(
            matches!(
                outcome,
                Committed::Refused(flwrs_plugin_kit::state::Broken::Keys { would: 3, max: 2 })
            ),
            "{name}: {outcome:?}"
        );
        // Replacing a key and shrinking are fine.
        applied(&*store, &a, None, &puts(&[("a", "9")]), &tight).await;
        let big = "x".repeat(200);
        let outcome = store
            .commit(&a, None, &puts(&[("a", &big)]), &tight, now_ms())
            .await
            .unwrap();
        assert!(matches!(outcome, Committed::Refused(_)), "{name}");
        assert!(
            store
                .get(&a, &["c".into()], now_ms())
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn slots_are_fenced_each() {
    for (name, store, _cleanup, _dir) in backends().await {
        let a = node("counter", "spread", "n1");
        let at = |slot, epoch| Some(Fence::Slot { slot, epoch });
        // Two instances: one holds slot 0 at epoch 3, the other slot 1 at 5.
        store.claim_slots(&a, &[(0, 3)]).await.unwrap();
        store.claim_slots(&a, &[(1, 5)]).await.unwrap();
        applied(&*store, &a, at(0, 3), &puts(&[("k0", "a")]), &rules()).await;
        applied(&*store, &a, at(1, 5), &puts(&[("k1", "b")]), &rules()).await;
        // Slot 0 moves on (epoch 6): its previous host is fenced, the other
        // slot's isn't.
        store.claim_slots(&a, &[(0, 6)]).await.unwrap();
        let late = store
            .commit(&a, at(0, 3), &puts(&[("k0", "late")]), &rules(), now_ms())
            .await
            .unwrap();
        assert_eq!(late, Committed::Fenced { theirs: 6 }, "{name}");
        assert!(
            matches!(
                store.claim_slots(&a, &[(0, 3)]).await,
                Err(StoreError::Fenced(_))
            ),
            "{name}"
        );
        applied(&*store, &a, at(1, 5), &puts(&[("k1", "c")]), &rules()).await;
        applied(&*store, &a, at(0, 6), &puts(&[("k0", "d")]), &rules()).await;
        let got = store
            .get(&a, &["k0".into(), "k1".into()], now_ms())
            .await
            .unwrap();
        assert_eq!(
            text(got),
            [("k0".into(), "d".into()), ("k1".into(), "c".into())],
            "{name}"
        );
        // A slot never claimed refuses.
        let never = store
            .commit(&a, at(2, 1), &puts(&[("k2", "x")]), &rules(), now_ms())
            .await
            .unwrap();
        assert_eq!(never, Committed::Fenced { theirs: 0 }, "{name}");
    }
}

#[tokio::test]
async fn a_previous_owner_is_fenced() {
    for (name, store, _cleanup, _dir) in backends().await {
        let a = node("counter", "s1", "n1");
        store.claim(&a, 1).await.unwrap();
        applied(
            &*store,
            &a,
            Some(Fence::Node(1)),
            &puts(&[("k", "old")]),
            &rules(),
        )
        .await;
        store.claim(&a, 2).await.unwrap();
        let outcome = store
            .commit(
                &a,
                Some(Fence::Node(1)),
                &puts(&[("k", "late")]),
                &rules(),
                now_ms(),
            )
            .await
            .unwrap();
        assert_eq!(outcome, Committed::Fenced { theirs: 2 }, "{name}");
        assert!(matches!(
            store.claim(&a, 1).await,
            Err(StoreError::Fenced(_))
        ));
        applied(
            &*store,
            &a,
            Some(Fence::Node(2)),
            &puts(&[("k", "new")]),
            &rules(),
        )
        .await;
        let got = store.get(&a, &["k".into()], now_ms()).await.unwrap();
        assert_eq!(text(got), [("k".into(), "new".into())], "{name}");
        // Every node's fence is its own.
        store.claim(&node("counter", "s1", "n2"), 1).await.unwrap();
        store
            .claim(&node("file-source", "s1", "n1"), 1)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn gone_nodes_are_collected() {
    for (name, store, _cleanup, _dir) in backends().await {
        for (scene, n) in [("s1", "n1"), ("s1", "n2"), ("s2", "n1")] {
            let key = node("counter", scene, n);
            applied(&*store, &key, None, &puts(&[("k", "v")]), &rules()).await;
        }
        let key = node("file-source", "s2", "f1");
        applied(&*store, &key, None, &puts(&[("k", "v")]), &rules()).await;
        store.claim(&node("counter", "s2", "n1"), 3).await.unwrap();
        assert_eq!(
            store.plugins().await.unwrap(),
            ["counter", "file-source"],
            "{name}"
        );
        let live: HashMap<String, HashSet<String>> =
            HashMap::from([("s1".to_string(), HashSet::from(["n1".to_string()]))]);
        collect(&*store, &live).await.unwrap();
        let mut left = store.nodes("counter").await.unwrap();
        left.sort();
        assert_eq!(left, [("s1".to_string(), "n1".to_string())], "{name}");
        assert!(
            store.nodes("file-source").await.unwrap().is_empty(),
            "{name}"
        );
        // The node's fence went with it: a new one starts at any epoch.
        store.claim(&node("counter", "s2", "n1"), 1).await.unwrap();
    }
}

#[test]
fn long_plugin_ids_get_a_hashed_schema_name() {
    let id = "a".repeat(64);
    let name = schema_name("flwrs_state", &id);
    assert_eq!(name.len(), 63);
    assert_ne!(name, schema_name("flwrs_state", &"a".repeat(63)));
    assert_eq!(
        plugin_of("flwrs_state", "flwrs_state_kv"),
        Some("kv".into())
    );
    assert_eq!(plugin_of("flwrs_state", "flwrs_statex_kv"), None);
}
