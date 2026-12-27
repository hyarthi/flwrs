//! Partitioned scenes on a single server: every slot is here, so nothing
//! is forwarded, but events carry their key's hash along their trace.

use super::*;
use crate::modules::scene::service::SceneInput;
use crate::modules::slots::{NodePartition, Partitioning};

#[tokio::test]
async fn events_carry_their_keys_hash_along_the_trace() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.f.scene().await.id;
    let input = SceneInput {
        name: "partitioned".into(),
        defaults: crate::modules::node_config::SceneDefaults {
            partitioning: Some(
                serde_json::from_value::<Partitioning>(json!({"slots": 4})).unwrap(),
            ),
            ..Default::default()
        },
        ..Default::default()
    };
    s.f.service.update_scene(&scene, &input).await.unwrap();
    let key = serde_json::to_value(NodePartition {
        key: vec!["text".into()],
        ..Default::default()
    })
    .unwrap();
    let source = s
        .node_with(&scene, "t-source", json!({ "partition": key }))
        .await;
    let upper = s.node(&scene, "t-upper").await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &upper).await;
    s.edge(&scene, &upper, &sink).await;
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();

    let lines = s.wait_lines(3).await;
    assert_eq!(texts(&lines, &sink), ["A", "B", "C"]);
    for line in &lines {
        // The source's key (its lower-case text), kept through the
        // transform, whose output has another text.
        let hash = twox_hash::XxHash3_64::oneshot(line[1].to_lowercase().as_bytes());
        assert_eq!(line[6], hash.to_string(), "{line:?}");
    }
    let status = s.status(&scene).await;
    let partition = status.partition.expect("a partitioned scene");
    assert_eq!(partition.slots, 4);
    assert_eq!(
        partition.here,
        vec![crate::modules::slots::SlotRange::new(0, 4).unwrap()]
    );
    assert_eq!((partition.forwarded, partition.arrived), (0, 0));
}

#[tokio::test]
async fn scenes_without_partitioning_carry_no_key() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let key = json!({ "partition": { "key": ["text"] } });
    let source = s.node_with(&scene, "t-source", key).await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &sink).await;
    s.director.reload(&scene).await.unwrap();
    let lines = s.wait_lines(3).await;
    assert!(lines.iter().all(|l| l[6] == "-"), "{lines:?}");
    assert!(s.status(&scene).await.partition.is_none());
}

#[tokio::test]
async fn a_constant_key_puts_every_trace_in_one_slot() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.f.scene().await.id;
    let input = SceneInput {
        name: "constant".into(),
        defaults: crate::modules::node_config::SceneDefaults {
            partitioning: Some(
                serde_json::from_value::<Partitioning>(json!({"slots": 4})).unwrap(),
            ),
            ..Default::default()
        },
        ..Default::default()
    };
    s.f.service.update_scene(&scene, &input).await.unwrap();
    let key = json!({ "partition": { "constant": "orders" } });
    let source = s.node_with(&scene, "t-source", key).await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &sink).await;
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    let lines = s.wait_lines(3).await;
    let hash = twox_hash::XxHash3_64::oneshot(b"orders").to_string();
    assert!(lines.iter().all(|l| l[6] == hash), "{lines:?}");
}
