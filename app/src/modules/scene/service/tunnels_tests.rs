//! Scene tunnels in the scene service: one sink per broadcast id, the
//! sources' schema copies, the checks and the list.

use super::tests::{fixture, node_input};
use super::*;
use crate::modules::tunnel::{SINK, SOURCE};
use serde_json::json;

fn temps(fields: Value) -> Value {
    json!({"launch_args": {"broadcast_id": "temps", "schema": {"fields": fields}}})
}

#[tokio::test]
async fn a_broadcast_id_has_one_sink_and_sources_copy_its_schema() {
    let f = fixture().await;
    let a = f.scene().await;
    let b = f.scene().await;
    let t = json!([{"key": "t", "type": "F64"}]);
    let sink = f.node(&a.id, SINK, temps(t.clone())).await;
    assert_eq!(sink.node_type, "SINK");

    // A second sink with the id, in another scene: refused.
    let err = f
        .service
        .create_node(&b.id, node_input(SINK, temps(json!([]))))
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::Conflict(..)), "{err:?}");

    // A source gets the sink's schema, whatever it was sent.
    let source = f
        .node(
            &b.id,
            SOURCE,
            json!({"launch_args": {"broadcast_id": "temps", "schema": {"fields": []}}}),
        )
        .await;
    assert_eq!(source.config.launch_args["schema"]["fields"], t);
    assert!(f.service.check(&b.id).await.unwrap().problems.is_empty());

    // The sink's schema changes: the sync updates the source.
    let t2 = json!([{"key": "t", "type": "F64"}, {"key": "unit", "type": "STRING"}]);
    f.service
        .update_node(&a.id, &sink.id, node_input(SINK, temps(t2.clone())))
        .await
        .unwrap();
    assert_eq!(f.service.sync_tunnels().await.unwrap(), 1);
    assert_eq!(f.service.sync_tunnels().await.unwrap(), 0, "settled");
    let source = f.service.get_node(&b.id, &source.id).await.unwrap();
    assert_eq!(source.config.launch_args["schema"]["fields"], t2);

    let list = f.service.tunnels().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].broadcast_id, "temps");
    assert_eq!(list[0].sinks.len(), 1);
    assert_eq!(list[0].sources[0].node_id, source.id);
}

#[tokio::test]
async fn a_source_without_a_sink_is_a_problem() {
    let f = fixture().await;
    let s = f.scene().await;
    let source = f
        .node(
            &s.id,
            SOURCE,
            json!({"launch_args": {"broadcast_id": "nobody"}}),
        )
        .await;
    assert!(source.config.launch_args.get("schema").is_none());
    let check = f.service.check(&s.id).await.unwrap();
    assert!(
        check.problems.iter().any(|p| p.contains("no tunnel sink")),
        "{check:?}"
    );
    // Built-ins can't be remote.
    let err = f
        .service
        .create_node(
            &s.id,
            node_input(
                SOURCE,
                json!({"launch": "remote", "token": "t0123456789abcdef", "launch_args": {"broadcast_id": "x"}}),
            ),
        )
        .await;
    assert!(err.is_err(), "{err:?}");
}

#[tokio::test]
async fn builtins_cant_be_deleted_from_the_registry() {
    let f = fixture().await;
    let plugins = f.plugins.service;
    assert!(plugins.list().await.unwrap().iter().any(|p| p.id == SINK));
    assert!(matches!(
        plugins.delete(SINK).await,
        Err(crate::modules::plugin::service::ServiceError::BuiltIn(_))
    ));
}

#[tokio::test]
async fn sources_copy_their_sinks_transport() {
    let f = fixture().await;
    let a = f.scene().await;
    let b = f.scene().await;
    let mut args = temps(json!([]));
    args["launch_args"]["transport"] = json!({"type": "log", "retention": "2h"});
    let sink = f.node(&a.id, SINK, args.clone()).await;
    // Whatever the source was sent, it gets the sink's.
    let source = f
        .node(
            &b.id,
            SOURCE,
            json!({"launch_args": {"broadcast_id": "temps", "transport": {"type": "push"}, "start_from": "earliest"}}),
        )
        .await;
    assert_eq!(
        source.config.launch_args["transport"],
        json!({"type": "log", "retention": "2h"})
    );
    assert_eq!(source.config.launch_args["start_from"], "earliest");
    // Back to push (unset): the copy goes.
    f.service
        .update_node(&a.id, &sink.id, node_input(SINK, temps(json!([]))))
        .await
        .unwrap();
    assert_eq!(f.service.sync_tunnels().await.unwrap(), 1);
    let source = f.service.get_node(&b.id, &source.id).await.unwrap();
    assert!(source.config.launch_args.get("transport").is_none());
    // A transport that doesn't hold: the sink's scene check says so.
    args["launch_args"]["transport"] = json!({"type": "log", "retention": "5s"});
    f.service
        .update_node(&a.id, &sink.id, node_input(SINK, args))
        .await
        .unwrap();
    let check = f.service.check(&a.id).await.unwrap();
    assert!(
        check.problems.iter().any(|p| p.contains("retention")),
        "{check:?}"
    );
}
