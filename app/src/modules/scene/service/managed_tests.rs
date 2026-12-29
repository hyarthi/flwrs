//! Managed scenes: the service, and the API's guard in front of the rest.

use super::managed::{ManagedEdge, ManagedInput};
use super::tests::{Fixture, fixture, node_input};
use super::*;
use crate::modules::scene::api::Api;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

const MANAGER: &str = "kubernetes:apps/orders";

fn edge(from: &str, to: &str) -> ManagedEdge {
    ManagedEdge {
        name: None,
        from: from.into(),
        to: to.into(),
        mapping: Value::Null,
    }
}

fn wanted(timeout: i64) -> ManagedInput {
    ManagedInput {
        scene: SceneInput::named("orders"),
        enabled: false,
        nodes: [
            ("in".to_string(), node_input("test-source", Value::Null)),
            (
                "out".to_string(),
                node_input("test-sink", json!({"launch_args": {"timeout": timeout}})),
            ),
        ]
        .into(),
        edges: vec![edge("in", "out")],
        known_id: None,
    }
}

async fn enable(f: &Fixture, scene_id: &str) {
    let db = f.plugins.service.db().raw();
    db.execute(
        "UPDATE scenes SET enabled = TRUE WHERE id = ?1",
        flwrs_core::sqlite::args![scene_id],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_managed_scene_is_made_and_kept_as_given() {
    let f = fixture().await;
    let first = f.service.put_managed(MANAGER, wanted(5)).await.unwrap();
    assert!(first.changed);
    assert_eq!(first.scene.managed_by.as_deref(), Some(MANAGER));
    let id = first.scene.id.clone();
    let edges = f.service.list_edges(&id).await.unwrap();
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].source_node_id, first.nodes["in"]);

    // The same again: nothing's written, nothing's reloaded.
    enable(&f, &id).await;
    let mut same = wanted(5);
    same.enabled = true;
    let again = f.service.put_managed(MANAGER, same).await.unwrap();
    assert!(!again.changed);
    assert_eq!(again.scene.revision, first.scene.revision);
    assert_eq!(again.nodes, first.nodes);
    assert!(f.commands().await.is_empty());

    // A changed node keeps its id; a key that's gone takes its node and edge.
    let mut other = wanted(9);
    other.enabled = true;
    let third = f.service.put_managed(MANAGER, other).await.unwrap();
    assert!(third.changed);
    let sink = f.service.get_node(&id, &first.nodes["out"]).await.unwrap();
    assert_eq!(sink.config.launch_args, json!({"timeout": 9}));
    assert_eq!(f.commands().await, vec![format!("reload {id}")]);
    let mut less = wanted(9);
    less.enabled = true;
    less.nodes.remove("in");
    less.edges.clear();
    f.service.put_managed(MANAGER, less).await.unwrap();
    assert_eq!(f.service.list_nodes(&id).await.unwrap().len(), 1);
    assert!(f.service.list_edges(&id).await.unwrap().is_empty());

    // Another manager's scene is another one, with ids of its own.
    let b = f
        .service
        .put_managed("kubernetes:apps/b", wanted(5))
        .await
        .unwrap();
    assert_ne!(b.scene.id, id);
    assert_ne!(b.nodes["out"], first.nodes["out"]);

    f.service.delete_managed(MANAGER).await.unwrap();
    assert!(f.service.get_scene(&id).await.is_err());
    assert!(f.service.delete_managed(MANAGER).await.is_err());
}

#[tokio::test]
async fn a_wrong_graph_is_refused_whole() {
    let f = fixture().await;
    let id = f
        .service
        .put_managed(MANAGER, wanted(5))
        .await
        .unwrap()
        .scene
        .id;

    let mut bad = wanted(5);
    bad.nodes
        .insert("no spaces".into(), node_input("x", json!({})));
    bad.edges.push(edge("in", "nowhere"));
    bad.edges.push(edge("in", "out"));
    let Err(ServiceError::Invalid(problems)) = f.service.put_managed(MANAGER, bad).await else {
        panic!("refused");
    };
    assert_eq!(problems.len(), 3, "{problems:?}");

    let Err(ServiceError::Invalid(problems)) = f.service.put_managed(MANAGER, wanted(0)).await
    else {
        panic!("refused");
    };
    assert!(problems[0].starts_with("nodes.out: "), "{problems:?}");
    let sink = f.service.list_nodes(&id).await.unwrap();
    assert!(
        sink.iter()
            .any(|n| n.config.launch_args == json!({"timeout": 5}))
    );
}

#[tokio::test]
async fn a_scene_that_cannot_run_yet_says_why() {
    let f = fixture().await;
    let mut on = wanted(5);
    on.enabled = true;
    // The fixture's source has no files, so the scene can't be enabled.
    let put = f.service.put_managed(MANAGER, on).await.unwrap();
    assert!(!put.scene.enabled);
    assert!(!put.not_enabled.is_empty());
    assert_eq!(f.service.list_nodes(&put.scene.id).await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_secret_left_out_is_unset() {
    let f = fixture().await;
    let with = |mut args: Value| {
        args["schemas"] = json!({"in": {"fields": []}});
        let mut input = wanted(5);
        input.nodes = [(
            "s".to_string(),
            node_input("test-script", json!({"launch_args": args})),
        )]
        .into();
        input.edges.clear();
        input
    };
    let put = f
        .service
        .put_managed(MANAGER, with(json!({"script": "return 1", "api_key": "k"})))
        .await
        .unwrap();
    let node = put.nodes["s"].clone();
    let args = async || {
        let n = f.service.get_node(&put.scene.id, &node).await.unwrap();
        n.config.launch_args
    };
    assert_eq!(args().await["api_key"], "k");
    let put = f
        .service
        .put_managed(MANAGER, with(json!({"script": "return 1"})))
        .await
        .unwrap();
    assert!(put.changed);
    assert_eq!(args().await.get("api_key"), None);
    assert_eq!(args().await["script"], "return 1");
}

#[tokio::test]
async fn a_released_scene_is_not_made_twice() {
    let f = fixture().await;
    let id = f
        .service
        .put_managed(MANAGER, wanted(5))
        .await
        .unwrap()
        .scene
        .id;
    let free = f.service.release(&id).await.unwrap();
    assert_eq!(free.managed_by, None);
    assert_eq!(f.service.get_scene(&id).await.unwrap().managed_by, None);

    let mut known = wanted(5);
    known.known_id = Some(id.clone());
    let refused = f.service.put_managed(MANAGER, known.clone()).await;
    assert!(matches!(refused, Err(ServiceError::Conflict(..))));
    // Once people have deleted it, it's made again.
    f.service.delete_scene(&id).await.unwrap();
    let new = f.service.put_managed(MANAGER, known).await.unwrap();
    assert_ne!(new.scene.id, id);
}

async fn call(f: &Fixture, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = Api::build_router(f.service).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn only_its_manager_changes_a_managed_scene() {
    let f = fixture().await;
    let managed = "/scenes/managed/kubernetes:apps%2Forders";
    let body = json!({
        "scene": {"name": "orders"},
        "enabled": false,
        "nodes": {
            "in": {"plugin_id": "test-source"},
            "out": {"plugin_id": "test-sink", "config": {"launch_args": {"timeout": 5}}},
        },
        "edges": [{"from": "in", "to": "out"}],
    });
    let (status, put) = call(&f, "PUT", managed, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{put}");
    assert_eq!(put["scene"]["managed_by"], MANAGER);
    let (_, got) = call(&f, "GET", managed, Value::Null).await;
    assert_eq!(got["id"], put["scene"]["id"]);

    let base = format!("/scenes/by-id/{}", got["id"].as_str().unwrap());
    let node = format!(
        "{base}/nodes/by-id/{}",
        put["nodes"]["out"].as_str().unwrap()
    );
    let changes = [
        ("PUT", base.clone()),
        ("DELETE", base.clone()),
        ("POST", format!("{base}/enable")),
        ("POST", format!("{base}/disable")),
        ("POST", format!("{base}/nodes")),
        ("PUT", node.clone()),
        ("DELETE", node.clone()),
        ("POST", format!("{node}/configure")),
        ("PUT", format!("{node}/uploads/a.txt")),
        ("DELETE", format!("{node}/workdir")),
        ("POST", format!("{base}/edges")),
        ("POST", format!("{base}/draft")),
        ("PUT", format!("{base}/draft/settings")),
        ("POST", format!("{base}/draft/nodes")),
        ("POST", format!("{base}/graph/batch")),
    ];
    for (method, uri) in &changes {
        let (status, e) = call(&f, method, uri, json!({})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{method} {uri}: {e}");
        assert!(
            e["error"].as_str().unwrap().contains(MANAGER),
            "{method} {uri}: {e}"
        );
    }
    // Its manager's own files.
    let uploads = format!("{managed}/nodes/out/uploads");
    let (status, e) = call(&f, "PUT", &format!("{uploads}/a.txt"), json!("x")).await;
    assert_eq!(status, StatusCode::CREATED, "{e}");
    let (_, list) = call(&f, "GET", &uploads, Value::Null).await;
    assert_eq!(list[0]["name"], "a.txt");
    // Which the next put of the scene leaves there.
    let (_, put) = call(&f, "PUT", managed, body).await;
    assert_eq!(put["changed"], false);
    let (_, list) = call(&f, "GET", &uploads, Value::Null).await;
    assert_eq!(list[0]["name"], "a.txt");
    // Looking, and moving nodes about on the canvas, is fine.
    for (method, uri, body) in [
        ("GET", base.clone(), Value::Null),
        ("GET", format!("{base}/nodes"), Value::Null),
        ("PATCH", format!("{base}/layout"), json!({"nodes": {}})),
    ] {
        let (status, e) = call(&f, method, &uri, body).await;
        assert!(status.is_success(), "{method} {uri}: {status} {e}");
    }

    let (status, _) = call(&f, "POST", &format!("{base}/release"), Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&f, "POST", &format!("{base}/draft"), Value::Null).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = call(&f, "GET", managed, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
