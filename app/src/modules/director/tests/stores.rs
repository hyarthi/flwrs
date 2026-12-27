//! Node queues in named stores: where they live, a store this server lacks,
//! a node moving to another store, and the order of a store's lifecycle.

use super::*;
use crate::modules::director::queue::QueueStores;
use crate::modules::director::queue::store::{
    Durability, Fence, LiveQueues, Opened, QueueBackend, QueueId, QueueStoreSettings,
};
use crate::modules::scene::service::SceneInput;
use crate::modules::scene::service::ServiceError;
use async_trait::async_trait;
use flwrs_core::store::{StoreError, Stores};
use std::collections::HashSet;
use std::sync::Arc;

/// The built-in store in `<dir>/spool`, and `other` in `<dir>/other/spool`.
fn two_stores(dir: &Path) -> QueueStores {
    let text = format!(
        "[sqlite]\nbackend = \"sqlite\"\ndir = \"{}\"\n[other]\nbackend = \"sqlite\"\ndir = \"{}\"",
        dir.display(),
        dir.join("other").display()
    );
    let stores = Stores::parse(&text.parse::<toml::Table>().unwrap()).unwrap();
    QueueStores::new(
        &stores,
        &QueueStoreSettings {
            picks: crate::modules::director::queue::picks::StorePicks {
                any: Some(flwrs_core::store::BUILT_IN.into()),
                ..Default::default()
            },
            spool_dir: "spool".into(),
            min_free_bytes: 0,
            postgres_schema: "flwrs_queues".into(),
            postgres_tables: Default::default(),
            ledger: crate::modules::director::queue::ledger::Ledger::of_server(),
        },
    )
    .unwrap()
}

/// A durable scene: a source and a gated sink whose queue is in `store`.
async fn durable_scene(s: &Setup, store: Option<&str>) -> (String, String) {
    let scene = s.f.scene().await.id;
    let input = SceneInput {
        name: "durable".into(),
        defaults: crate::modules::node_config::SceneDefaults {
            durable: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    s.f.service.update_scene(&scene, &input).await.unwrap();
    let source = s.node(&scene, "t-source").await;
    let runtime = match store {
        Some(store) => json!({"runtime": {"queue": {"store": store}}}),
        None => json!(null),
    };
    let sink = s.node_with(&scene, "t-gated-sink", runtime).await;
    s.edge(&scene, &source, &sink).await;
    (scene, sink)
}

/// Waits until the sink's queue holds `n` events and has written `n` in this
/// run (`disk_len` counts events still waiting to be written too: a queue
/// closed before it wrote them drops them, their producer unacknowledged).
async fn wait_kept(s: &Setup, scene: &str, sink: &str, n: u64) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let q = queue_of(s, scene, sink).await;
        if q.disk_len >= n && q.spilled >= n {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{n} events kept");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn files_in(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |d| d.count())
}

#[tokio::test]
async fn a_queue_lives_in_the_store_its_node_names() {
    let mut s = setup().await;
    s.queue_stores = Some(two_stores(s.dir.path()));
    s.start_director(32).await;
    let (scene, sink) = durable_scene(&s, Some("other")).await;
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    wait_kept(&s, &scene, &sink, 3).await;
    let other = s.dir.path().join("other/spool").join(&scene);
    assert!(files_in(&other) > 0, "in the node's store");
    assert_eq!(files_in(&s.dir.path().join("spool").join(&scene)), 0);

    // Stopped, then purged: the store that holds it drops it.
    s.f.service.set_enabled(&scene, false).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    assert_eq!(s.director.purge(&scene, Some(&sink)).await.unwrap(), 3);
}

#[tokio::test]
async fn a_node_moved_to_another_store_gets_a_fresh_queue() {
    let mut s = setup().await;
    s.queue_stores = Some(two_stores(s.dir.path()));
    s.start_director(32).await;
    let (scene, sink) = durable_scene(&s, Some("other")).await;
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    wait_kept(&s, &scene, &sink, 3).await;

    // The scene's default store now (the node leaves its own out).
    let node = s.f.service.get_node(&scene, &sink).await.unwrap();
    let mut input = node_input("t-gated-sink", json!(null));
    input.name = node.name.clone();
    s.f.service.update_node(&scene, &sink, input).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    let queue = queue_of(&s, &scene, &sink).await;
    assert!(queue.durable);
    assert_eq!(queue.disk_len, 0, "a fresh queue in the other store");
}

#[tokio::test]
async fn a_queue_store_this_server_lacks_is_a_problem() {
    let mut s = setup().await;
    s.start_director(32).await;
    let (scene, sink) = durable_scene(&s, Some("nope")).await;
    let check = s.f.service.check(&scene).await.unwrap();
    assert!(
        check
            .problems
            .iter()
            .any(|p| p.contains(&sink) && p.contains("unknown store \"nope\"")),
        "{check:?}"
    );
    let err = s.f.service.set_enabled(&scene, true).await.unwrap_err();
    assert!(matches!(err, ServiceError::Conflict(..)), "{err:?}");
}

/// The built-in store, and `broker` (a NATS or Kafka store, by its section),
/// with a ledger of the test's own.
#[cfg(any(feature = "nats", feature = "kafka"))]
fn with_broker(dir: &Path, broker: &str) -> QueueStores {
    let text = format!(
        "[sqlite]\nbackend = \"sqlite\"\ndir = \"{}\"\n[broker]\n{broker}",
        dir.display()
    );
    let stores = Stores::parse(&text.parse::<toml::Table>().unwrap()).unwrap();
    QueueStores::new(
        &stores,
        &QueueStoreSettings {
            picks: crate::modules::director::queue::picks::StorePicks {
                any: Some(flwrs_core::store::BUILT_IN.into()),
                ..Default::default()
            },
            spool_dir: "spool".into(),
            min_free_bytes: 0,
            postgres_schema: "flwrs_queues".into(),
            postgres_tables: Default::default(),
            ledger: crate::modules::director::queue::ledger::Ledger::fixed(Arc::new(
                crate::modules::director::queue::ledger::MemoryLedger::default(),
            )),
        },
    )
    .unwrap()
}

/// A durable queue on a broker (`runtime.queue.durable_store`) keeps its
/// events across a stop and a start, and a purge drops them.
#[cfg(any(feature = "nats", feature = "kafka"))]
async fn durable_on_a_broker(broker: &str) {
    let mut s = setup().await;
    s.queue_stores = Some(with_broker(s.dir.path(), broker));
    s.start_director(32).await;
    let scene = s.f.scene().await.id;
    let input = SceneInput {
        name: "durable".into(),
        defaults: crate::modules::node_config::SceneDefaults {
            durable: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    s.f.service.update_scene(&scene, &input).await.unwrap();
    let source = s.node(&scene, "t-source").await;
    let sink = s
        .node_with(
            &scene,
            "t-gated-sink",
            json!({"runtime": {"queue": {"durable_store": "broker"}}}),
        )
        .await;
    s.edge(&scene, &source, &sink).await;
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    wait_kept(&s, &scene, &sink, 3).await;
    assert_eq!(
        files_in(&s.dir.path().join("spool").join(&scene)),
        0,
        "nothing in the SQLite store"
    );

    // Stopped and started again: the queue is adopted, its events kept.
    s.f.service.set_enabled(&scene, false).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    wait_kept(&s, &scene, &sink, 3).await;

    s.f.service.set_enabled(&scene, false).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    let purged = s.director.purge(&scene, Some(&sink)).await.unwrap();
    assert!(purged >= 3, "purged {purged}");
}

#[cfg(feature = "nats")]
#[tokio::test]
async fn a_durable_queue_on_nats_survives_a_restart() {
    let Some(store) = flwrs_core::nats::test_store() else {
        return;
    };
    let prefix = flwrs_core::testing::test_name();
    let _dropped = flwrs_core::nats::drop_streams_later(&store, &prefix);
    durable_on_a_broker(&format!(
        "backend = \"nats\"\nurl = \"{}\"\ntls = \"disable\"\nstream_prefix = \"{prefix}\"",
        store.url
    ))
    .await;
}

#[cfg(feature = "kafka")]
#[tokio::test]
async fn a_durable_queue_on_kafka_survives_a_restart() {
    let Some(store) = flwrs_core::kafka::test_store() else {
        return;
    };
    let prefix = flwrs_core::testing::test_name();
    let _dropped = flwrs_core::kafka::drop_topics_later(&store, &prefix);
    durable_on_a_broker(&format!(
        "backend = \"kafka\"\nbootstrap = [\"{}\"]\ntls = \"disable\"\ntopic_prefix = \"{prefix}\"\nreplication_factor = 1",
        store.bootstrap.join("\", \"")
    ))
    .await;
}

/// The built-in SQLite backend, noting each lifecycle call.
struct Recording {
    inner: crate::modules::director::queue::store::QueueStores,
    calls: Arc<parking_lot::Mutex<Vec<String>>>,
}

impl Recording {
    fn backend(&self) -> Arc<dyn QueueBackend> {
        self.inner.get(flwrs_core::store::BUILT_IN).unwrap()
    }

    fn note(&self, call: String) {
        self.calls.lock().push(call);
    }
}

#[async_trait]
impl QueueBackend for Recording {
    fn name(&self) -> &str {
        flwrs_core::store::BUILT_IN
    }

    async fn init(&self) -> Result<(), StoreError> {
        self.note("init".into());
        self.backend().init().await
    }

    async fn collect_garbage(&self, live: &LiveQueues) {
        self.note("collect_garbage".into());
        self.backend().collect_garbage(live).await
    }

    async fn prepare_scene(
        &self,
        scene: &str,
        durable: &HashSet<String>,
        fence: Fence,
    ) -> Result<(), StoreError> {
        self.note("prepare_scene".into());
        self.backend().prepare_scene(scene, durable, fence).await
    }

    async fn open(
        &self,
        queue: &QueueId,
        durability: Durability,
        adopt: bool,
    ) -> Result<Opened, StoreError> {
        self.note(format!("open {durability:?} adopt={adopt}"));
        self.backend().open(queue, durability, adopt).await
    }

    async fn drop_stored(
        &self,
        scene: &str,
        node: Option<&str>,
        fence: Fence,
    ) -> Result<u64, StoreError> {
        self.note("drop_stored".into());
        self.backend().drop_stored(scene, node, fence).await
    }

    async fn scene_stopped(&self, scene: &str) {
        self.note("scene_stopped".into());
        self.backend().scene_stopped(scene).await
    }

    async fn remove_scene(&self, scene: &str) {
        self.note("remove_scene".into());
        self.backend().remove_scene(scene).await
    }

    async fn has_room(&self, scene: &str, bytes: u64) -> Result<(), String> {
        self.backend().has_room(scene, bytes).await
    }
}

#[tokio::test]
async fn the_director_calls_a_stores_lifecycle_in_order() {
    let mut s = setup().await;
    let calls = Arc::new(parking_lot::Mutex::new(vec![]));
    let recording = Recording {
        inner: QueueStores::sqlite_at(&s.dir.path().join("spool"), 0),
        calls: calls.clone(),
    };
    s.queue_stores = Some(QueueStores::from_backends(vec![Arc::new(recording)]));
    s.start_director(32).await;
    let (scene, sink) = durable_scene(&s, None).await;
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    wait_kept(&s, &scene, &sink, 3).await;
    s.f.service.set_enabled(&scene, false).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    assert_eq!(s.director.purge(&scene, None).await.unwrap(), 3);
    s.f.service.delete_scene(&scene).await.unwrap();
    // The director learns it's gone on its reload.
    let _ = s.director.reload(&scene).await;
    let deadline = tokio::time::Instant::now() + WAIT;
    while !calls.lock().iter().any(|c| c == "remove_scene") {
        assert!(tokio::time::Instant::now() < deadline, "{:?}", calls.lock());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        *calls.lock(),
        [
            "init",
            "collect_garbage",
            "prepare_scene",
            "open Durable adopt=true",
            "scene_stopped",
            "drop_stored",
            "remove_scene"
        ]
    );
}
