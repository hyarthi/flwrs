//! The error catch at run time: failures in a scene become events of its
//! catch nodes, routed like any source's (a failed event's trace goes on).

use super::*;
use crate::modules::catch::CATCH;

/// The catch event's `kind` as the test sink's `text`.
fn kind_as_text() -> serde_json::Value {
    json!({"mode": "replace", "rules": [{"target": "text", "source": "kind"}]})
}

async fn catch_into_sink(s: &Setup, scene: &str, settings: serde_json::Value) -> (String, String) {
    let catch = s
        .node_with(scene, CATCH, json!({"launch_args": settings}))
        .await;
    let sink = s.node(scene, "t-sink").await;
    s.f.service
        .create_edge(scene, edge_input(&catch, &sink, kind_as_text()))
        .await
        .unwrap();
    (catch, sink)
}

#[tokio::test]
async fn dead_letters_are_caught_with_their_trace() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    // The catch nodes first: the scene runs as nodes are added, and the
    // source's events go at once.
    let (_, caught) = catch_into_sink(&s, &scene, json!({})).await;
    // Watches nobody: catches nothing.
    let (_, idle) = catch_into_sink(&s, &scene, json!({"nodes": ["nobody"]})).await;
    let source = s.node(&scene, "t-source").await;
    let failing = s
        .node_with(
            &scene,
            "t-failing-sink",
            json!({"runtime": {"delivery": {"retry_delay_ms": 10, "max_attempts": 2}}}),
        )
        .await;
    s.edge(&scene, &source, &failing).await;
    s.director.reload(&scene).await.unwrap();

    let lines = s.wait_lines(3).await;
    assert_eq!(texts(&lines, &caught), ["dead_letter"; 3]);
    for line in &lines {
        assert_eq!(
            line[4], source,
            "the failed event's trace goes on: {line:?}"
        );
        assert_eq!(
            line[2], "2",
            "source → failing sink, then the catch: {line:?}"
        );
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(texts(&s.lines(), &idle).is_empty());
}

#[tokio::test]
async fn mapping_errors_are_caught_by_kind_and_node() {
    let mut s = setup().await;
    s.start_director(32).await;
    // Enabled once it's whole (its catch node names the source).
    let scene = s.f.scene().await.id;
    let source = s.node(&scene, "t-source").await;
    let target = s.node(&scene, "t-sink").await;
    // "a" isn't JSON: each event fails the mapping.
    s.f.service
        .create_edge(
            &scene,
            edge_input(
                &source,
                &target,
                json!({"rules": [{"target": "text", "source": "text", "decode": "json"}]}),
            ),
        )
        .await
        .unwrap();
    let (_, caught) = catch_into_sink(
        &s,
        &scene,
        json!({"kinds": ["mapping_error"], "nodes": [source]}),
    )
    .await;
    let (_, other) = catch_into_sink(&s, &scene, json!({"kinds": ["dead_letter"]})).await;
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();

    let lines = s.wait_lines(3).await;
    assert_eq!(texts(&lines, &caught), ["mapping_error"; 3]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(texts(&s.lines(), &target).is_empty());
    assert!(texts(&s.lines(), &other).is_empty());
}

#[tokio::test]
async fn a_node_restart_is_caught_when_asked_for() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let (_, caught) = catch_into_sink(&s, &scene, json!({"kinds": ["node_failed"]})).await;
    let source = s.node(&scene, "t-source").await;
    let crashing = s.node(&scene, "t-crash-sink").await;
    s.edge(&scene, &source, &crashing).await;
    s.director.reload(&scene).await.unwrap();

    let deadline = tokio::time::Instant::now() + WAIT;
    while texts(&s.lines(), &caught).is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "{:?}", s.lines());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(texts(&s.lines(), &caught)[0], "node_failed");
}
