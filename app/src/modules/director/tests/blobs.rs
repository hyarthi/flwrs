//! Blobs (`BLOB_REF`) in running scenes: an event over a node's limit is
//! queued as a blob where its scene allows it, real SDK plugins read it and
//! send their own large outputs as blobs, and blobs go once delivered.

use super::*;
use crate::modules::director::inject::InjectWhat;
use crate::modules::inject::Make;

/// Blob files under the test store (the work folder left out).
fn stored_blobs() -> usize {
    let dir = std::env::temp_dir().join(format!("flwrs-blobs-test-{}", std::process::id()));
    walk(&dir)
        .iter()
        .filter(|p| !p.components().any(|c| c.as_os_str() == ".work"))
        .count()
}

#[tokio::test]
async fn large_events_travel_as_blobs_through_sdk_plugins() {
    // Set up: source → upper → sink, upper taking 128 bytes an event.
    let _store = crate::modules::blobs::testing::store();
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.f.scene().await.id;
    let input = crate::modules::scene::service::SceneInput {
        name: "blobs".into(),
        defaults: crate::modules::node_config::SceneDefaults {
            blob_fallback: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    s.f.service.update_scene(&scene, &input).await.unwrap();
    let source = s.node(&scene, "t-source").await;
    let upper = s
        .node_with(
            &scene,
            "t-upper",
            json!({"runtime": {"queue": {"max_event_bytes": 128}}}),
        )
        .await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &upper).await;
    s.edge(&scene, &upper, &sink).await;
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    s.wait_lines(3).await; // the source's own a, b, c

    // Act: an event too large for upper's queue.
    let made = crate::modules::blobs::get().unwrap().made();
    let text = "x".repeat(400);
    let report = s
        .director
        .inject(
            &scene,
            &source,
            InjectWhat::Make(Make::Values(json!({"text": text}))),
        )
        .await
        .unwrap();
    assert_eq!(report.queued, 1, "{report:?}");

    // Verify: upper read it from its blob, sent its own (too large for its
    // limit) as one, and the sink read that.
    let upper_text = text.to_uppercase();
    s.wait_text(&sink, |t| t == upper_text).await;
    // Two at least: the hub's for upper's queue, upper's own for its output.
    assert!(crate::modules::blobs::get().unwrap().made() >= made + 2);
    // Each blob goes once its entry is delivered.
    let deadline = tokio::time::Instant::now() + WAIT;
    while stored_blobs() > 0 {
        assert!(tokio::time::Instant::now() < deadline, "blobs left behind");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Clean up.
    s.stop_director().await;
}

#[tokio::test]
async fn a_tunnel_gives_each_source_its_own_blob() {
    use crate::modules::tunnel::{SINK, SOURCE};
    // Set up: two scenes each with a tunnel source into a sink, and a third
    // whose tunnel sink takes 128 bytes an event, blobs allowed.
    let _store = crate::modules::blobs::testing::store();
    let mut s = setup().await;
    s.start_director(32).await;
    let mut sinks = vec![];
    for _ in 0..2 {
        let to = s.enabled_scene().await;
        let exit = s
            .node_with(&to, SOURCE, json!({"launch_args": {"broadcast_id": "big"}}))
            .await;
        let sink = s.node(&to, "t-sink").await;
        s.edge(&to, &exit, &sink).await;
        s.director.reload(&to).await.unwrap();
        sinks.push(sink);
    }
    let from = s.f.scene().await.id;
    let input = crate::modules::scene::service::SceneInput {
        name: "big".into(),
        defaults: crate::modules::node_config::SceneDefaults {
            blob_fallback: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    s.f.service.update_scene(&from, &input).await.unwrap();
    let source = s.node(&from, "t-source").await;
    let tunnel_sink = s
        .node_with(
            &from,
            SINK,
            json!({
                "launch_args": {"broadcast_id": "big", "schema": {"fields": [{"key": "text", "type": "STRING"}]}},
                "runtime": {"queue": {"max_event_bytes": 128}}
            }),
        )
        .await;
    s.edge(&from, &source, &tunnel_sink).await;
    s.f.service.set_enabled(&from, true).await.unwrap();
    s.director.reload(&from).await.unwrap();
    s.wait_lines(6).await; // a, b, c in each scene

    // Act: an event too large for the tunnel sink's queue.
    let text = "y".repeat(400);
    let report = s
        .director
        .inject(
            &from,
            &source,
            InjectWhat::Make(Make::Values(json!({"text": text}))),
        )
        .await
        .unwrap();
    assert_eq!(report.queued, 1, "{report:?}");

    // Verify: both scenes get it whole, and no blob is left behind.
    for sink in &sinks {
        s.wait_text(sink, |t| t == text).await;
    }
    let deadline = tokio::time::Instant::now() + WAIT;
    while stored_blobs() > 0 {
        assert!(tokio::time::Instant::now() < deadline, "blobs left behind");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Clean up.
    s.stop_director().await;
}
