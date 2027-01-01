//! Warnings about a node's state starting over somewhere else.

use super::tests::{Fixture, fixture, node_input};
use super::*;
use serde_json::json;

/// `test-stateful`: keeps its state where `/state/backend` says.
async fn register(f: &Fixture) {
    let manifest = r#"{"manifest_version":2,"id":"test-stateful","name":"T","version":"1.0.0","type":"SINK","executable":"run","launch_args_schema":"l.json","payload_schemas":{"in":"i.json"},
        "state":{"setting":"/state/backend","values":{"local":"local","server":"server","database":"durable"},"default":"local"}}"#;
    let schema = r#"{"type":"object","additionalProperties":false,"properties":{
        "state":{"type":"object","properties":{"backend":{"enum":["local","server","database"]}}},
        "other":{"type":"string"}}}"#;
    let install = f.plugins.dir.path().join("installed-test-stateful");
    std::fs::create_dir_all(&install).unwrap();
    std::fs::write(install.join("run"), "").unwrap();
    f.plugins
        .service
        .db()
        .raw()
        .execute(
            "INSERT INTO plugins (id, name, version, \"type\", manifest, launch_args_schema, in_schema, install_path, archive_sha256) VALUES ('test-stateful', 'T', '1.0.0', 'SINK', ?1, ?2, ?3, ?4, 'x')",
            flwrs_core::sqlite::args![manifest, schema, r#"{"fields":[{"key":"text","type":"STRING"}]}"#, install.to_string_lossy().into_owned()],
        )
        .await
        .unwrap();
}

fn config(args: Value) -> Value {
    json!({"launch": "local", "launch_args": args})
}

#[tokio::test]
async fn a_save_moving_the_state_warns() {
    let f = fixture().await;
    register(&f).await;
    let scene = f.scene().await;
    let save = |store, id: Option<String>, args| {
        let f = &f;
        let scene = scene.id.clone();
        async move {
            f.service
                .save_node(
                    store,
                    &scene,
                    id.as_deref(),
                    node_input("test-stateful", config(args)),
                )
                .await
                .unwrap()
        }
    };

    // New, then unset → the default's own value, then another setting: the
    // same place each time.
    let node = save(Store::Live, None, json!({})).await;
    assert!(node.warnings.is_empty());
    let id = Some(node.id.clone());
    let same = save(
        Store::Live,
        id.clone(),
        json!({"state": {"backend": "local"}, "other": "x"}),
    )
    .await;
    assert!(same.warnings.is_empty(), "{:?}", same.warnings);

    // Live: against what it had.
    let moved = save(
        Store::Live,
        id.clone(),
        json!({"state": {"backend": "server"}}),
    )
    .await;
    assert_eq!(moved.warnings.len(), 1, "{:?}", moved.warnings);
    assert!(
        moved.warnings[0].contains("from local to server"),
        "{}",
        moved.warnings[0]
    );

    // A draft: against live, on each save and in the draft's check.
    let drafted = save(
        Store::Draft,
        id.clone(),
        json!({"state": {"backend": "database"}}),
    )
    .await;
    assert!(
        drafted.warnings[0].contains("from server to database"),
        "{:?}",
        drafted.warnings
    );
    let check = f.service.check_draft(&scene.id).await.unwrap();
    assert!(
        check
            .warnings
            .iter()
            .any(|w| w.starts_with(&format!("node {}", node.id))
                && w.contains("from server to database")),
        "{:?}",
        check.warnings
    );
    // Back to where live keeps it: nothing.
    let back = save(Store::Draft, id, json!({"state": {"backend": "server"}})).await;
    assert!(back.warnings.is_empty(), "{:?}", back.warnings);
    let check = f.service.check_draft(&scene.id).await.unwrap();
    assert!(
        !check.warnings.iter().any(|w| w.contains("state moves")),
        "{:?}",
        check.warnings
    );
}

/// What a move would lose: the node's queue kind and where it keeps its
/// state, and whether rebalancing may move the scene anyway.
#[tokio::test]
async fn mobility_follows_queues_state_and_allowance() {
    use crate::modules::scene::mobility::Mobility;
    let f = fixture().await;
    register(&f).await;
    let scene = f.scene().await;
    let node = |config: Value| {
        let f = &f;
        let scene = scene.id.clone();
        async move {
            f.service
                .save_node(
                    Store::Live,
                    &scene,
                    None,
                    node_input("test-stateful", config),
                )
                .await
                .unwrap()
        }
    };
    let mobility = |defaults: SceneDefaults| {
        let f = &f;
        let scene = scene.id.clone();
        async move {
            let mut conn = f.service.conn().await.unwrap();
            f.service
                .mobility_in(&mut *conn, Store::Live, &scene, &defaults)
                .await
                .unwrap()
        }
    };

    // State on the server, a durable queue: nothing lost.
    let a = node(
        json!({"launch": "local", "launch_args": {"state": {"backend": "server"}},
        "runtime": {"queue": {"durable": true}}}),
    )
    .await;
    let m = mobility(SceneDefaults::default()).await;
    assert_eq!(m.mobility, Mobility::Lossless, "{m:?}");
    assert!(m.may_rebalance);

    // A memory queue: drainable, still movable.
    let b = node(config(json!({"state": {"backend": "server"}}))).await;
    let m = mobility(SceneDefaults::default()).await;
    assert_eq!(m.mobility, Mobility::Drainable, "{m:?}");
    assert!(m.may_rebalance);
    assert_eq!(m.nodes.len(), 1);
    assert_eq!(m.nodes[0].node_id, b.id);

    // State in the node folder: lossy, pinned unless allowed (scene or node).
    let c = node(json!({"launch": "local", "launch_args": {},
        "runtime": {"queue": {"durable": true}}}))
    .await;
    let m = mobility(SceneDefaults::default()).await;
    assert_eq!(m.mobility, Mobility::Lossy, "{m:?}");
    assert!(!m.may_rebalance);
    assert!(m.pinned_by().unwrap().contains(&format!("node {}", c.id)));
    let allowed = SceneDefaults {
        allow_lossy_moves: Some(true),
        ..Default::default()
    };
    assert!(mobility(allowed.clone()).await.may_rebalance);
    f.service
        .update_node(
            &scene.id,
            &c.id,
            node_input(
                "test-stateful",
                json!({"launch": "local", "launch_args": {},
                    "runtime": {"queue": {"durable": true}, "allow_lossy_moves": true}}),
            ),
        )
        .await
        .unwrap();
    assert!(mobility(SceneDefaults::default()).await.may_rebalance);
    // The node's own setting wins over the scene's.
    f.service
        .update_node(
            &scene.id,
            &c.id,
            node_input(
                "test-stateful",
                json!({"launch": "local", "launch_args": {},
                    "runtime": {"queue": {"durable": true}, "allow_lossy_moves": false}}),
            ),
        )
        .await
        .unwrap();
    assert!(!mobility(allowed).await.may_rebalance);
    let _ = a;
}

#[test]
fn spread_scenes_need_state_on_the_server_split_by_slots() {
    let manifest = |slots: bool| -> flwrs_plugin::package::Manifest {
        serde_json::from_value(json!({"manifest_version": 2, "id": "s", "name": "S",
            "version": "1.0.0", "type": "SINK", "executable": "run",
            "payload_schemas": {"in": "i.json"}, "slots": slots,
            "state": {"setting": "/state/backend", "values": {"local": "local",
                "server": "server", "database": "durable"}, "default": "local"}}))
        .unwrap()
    };
    let server = json!({"state": {"backend": "server"}});
    assert_eq!(spread_state_problem(&manifest(true), &server), None);
    let not_split = spread_state_problem(&manifest(false), &server).unwrap();
    assert!(
        not_split.contains("doesn't split it by slots"),
        "{not_split}"
    );
    for (backend, kind) in [("local", "local"), ("database", "durable")] {
        let args = json!({"state": {"backend": backend}});
        let problem = spread_state_problem(&manifest(true), &args).unwrap();
        assert!(problem.contains(&format!("({kind})")), "{problem}");
    }
}

/// The NATS source's own manifest: core subjects and JetStream keep nothing
/// and can be shared by several instances, KV and object watches neither.
#[test]
fn the_nats_source_runs_on_several_instances_but_for_its_watches() {
    let manifest: flwrs_plugin::package::Manifest = serde_json::from_str(include_str!(
        "../../../../../plugins/nats_source/manifest.json"
    ))
    .unwrap();
    for args in [
        json!({}),
        json!({"mode": "core"}),
        json!({"mode": "jetstream"}),
    ] {
        assert_eq!(spread_state_problem(&manifest, &args), None, "{args}");
        assert!(manifest.shares_input(&args), "{args}");
    }
    for mode in ["kv", "object"] {
        let args = json!({"mode": mode});
        assert!(spread_state_problem(&manifest, &args).is_some(), "{mode}");
        assert!(!manifest.shares_input(&args), "{mode}");
    }
}

/// Which nodes of a cool scene run alone, by the plugins' own manifests:
/// sources that keep their place on the server and can't share their input.
#[test]
fn sources_with_their_place_on_the_server_run_alone() {
    use crate::modules::cool::runs_alone;
    let manifest =
        |text: &str| -> flwrs_plugin::package::Manifest { serde_json::from_str(text).unwrap() };
    let cdc = manifest(include_str!("../../../../../plugins/sql_cdc/manifest.json"));
    let nats = manifest(include_str!(
        "../../../../../plugins/nats_source/manifest.json"
    ));
    let kv = manifest(include_str!("../../../../../plugins/kv/manifest.json"));
    let on = |backend: &str| json!({"mode": "kv", "state": {"backend": backend}});
    for m in [&cdc, &nats] {
        assert!(runs_alone("SOURCE", &m.id, Some(m), &on("server")));
        assert!(!runs_alone("SOURCE", &m.id, Some(m), &on("local")));
        assert!(!runs_alone("SOURCE", &m.id, Some(m), &on("database")));
        assert_eq!(spread_state_problem(m, &on("server")), None);
    }
    // JetStream keeps nothing, and shares its input.
    let jetstream = json!({"mode": "jetstream", "state": {"backend": "server"}});
    assert!(!runs_alone(
        "SOURCE",
        "nats-source",
        Some(&nats),
        &jetstream
    ));
    // A kv node is no source: it's split by key, or shares its Redis.
    let backend = |kind: &str| json!({"backend": {"type": kind}});
    assert!(!runs_alone(
        "TRANSFORM",
        "kv",
        Some(&kv),
        &backend("server")
    ));
    for kind in ["server", "redis"] {
        assert_eq!(spread_state_problem(&kv, &backend(kind)), None, "{kind}");
    }
    for kind in ["sqlite", "database"] {
        assert!(
            spread_state_problem(&kv, &backend(kind)).is_some(),
            "{kind}"
        );
    }
}
