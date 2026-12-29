//! Dedup by an idempotency key (`runtime.dedup`) in running scenes: repeats
//! dropped and counted, caught when asked for, remembered across a restart
//! with `store`, set and changed without a restart.

use super::*;
use crate::modules::director::inject::InjectWhat;

/// An idle remote source feeding a sink with this `runtime`.
async fn scene_with(s: &Setup, runtime: serde_json::Value) -> (String, String, String) {
    let scene = s.f.scene().await.id;
    let source = s.node(&scene, "t-source").await;
    let sink = s
        .node_with(&scene, "t-sink", json!({ "runtime": runtime }))
        .await;
    s.edge(&scene, &source, &sink).await;
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    (scene, source, sink)
}

/// Sends `text` as the source's; whether the sink's queue took it.
async fn send(s: &Setup, scene: &str, source: &str, text: &str) -> bool {
    let what = InjectWhat::Make(crate::modules::inject::Make::Values(
        json!({ "text": text }),
    ));
    let r = s.director.inject(scene, source, what).await.unwrap();
    assert_eq!((r.targets, r.queued + r.duplicates), (1, 1), "{r:?}");
    assert!(r.stored);
    r.queued == 1
}

async fn deduplicated(s: &Setup, scene: &str, node: &str) -> u64 {
    let status = s.status(scene).await;
    let node = status.nodes.iter().find(|n| n.node_id == node).unwrap();
    assert_eq!(node.counters.dropped, 0);
    node.counters.deduplicated
}

#[tokio::test]
async fn repeats_are_dropped_and_the_setting_changes_without_a_restart() {
    let mut s = setup().await;
    s.start_director(32).await;
    let (scene, source, sink) = scene_with(&s, json!({"dedup": {"key": ["text"]}})).await;
    s.wait_lines(3).await; // the source's own: a, b, c
    assert!(send(&s, &scene, &source, "x").await);
    assert!(!send(&s, &scene, &source, "x").await);
    assert!(!send(&s, &scene, &source, "a").await);
    assert_eq!(deduplicated(&s, &scene, &sink).await, 2);

    // Off: the node keeps running and takes everything.
    let pid = |st: &SceneStatus| {
        let node = st.nodes.iter().find(|n| n.node_id == sink).unwrap();
        node.status.pid
    };
    let before = pid(&s.status(&scene).await);
    s.f.service
        .update_node(&scene, &sink, node_input("t-sink", json!({"runtime": {}})))
        .await
        .unwrap();
    s.director.reload(&scene).await.unwrap();
    assert!(send(&s, &scene, &source, "x").await);
    assert_eq!(pid(&s.status(&scene).await), before);
}

#[tokio::test]
async fn a_source_has_nothing_to_dedup() {
    let s = setup().await;
    let scene = s.f.scene().await.id;
    let config = json!({"runtime": {"dedup": {"key": ["text"]}}});
    let source = s.node_with(&scene, "t-source", config).await;
    let check = s.f.service.check(&scene).await.unwrap();
    assert!(
        check
            .problems
            .iter()
            .any(|p| p.contains(&source) && p.contains("runtime.dedup")),
        "{:?}",
        check.problems
    );
}

#[tokio::test]
async fn stored_keys_outlast_a_restart_until_a_purge() {
    let mut s = setup().await;
    s.start_director(32).await;
    let runtime = json!({"queue": {"durable": true}, "dedup": {"key": ["text"], "store": true}});
    let (scene, source, sink) = scene_with(&s, runtime).await;
    s.wait_lines(3).await;
    assert!(send(&s, &scene, &source, "x").await);
    s.stop_director().await;

    s.start_director(32).await;
    // Its new run's a, b and c were seen too.
    let deadline = tokio::time::Instant::now() + WAIT;
    while deduplicated(&s, &scene, &sink).await < 3 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!send(&s, &scene, &source, "x").await);
    assert_eq!(s.wait_lines(4).await.len(), 4);

    s.director.purge(&scene, Some(&sink)).await.unwrap();
    assert!(send(&s, &scene, &source, "x").await);
}
