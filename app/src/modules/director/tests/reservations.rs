//! Reservations at run time: a scene whose nodes would hold what another
//! node holds doesn't start; a running scene keeps its graph when an update
//! would clash; a stopped scene's reservations go.

use super::*;
use crate::modules::director::handle::SceneState;
use crate::modules::reservations::ResourceType;

const PLUGIN: &str = "t-files-sink";

/// Installs [`PLUGIN`]: the test sink with a `dir` setting it reserves (not
/// delivered to the script).
async fn register(s: &Setup) {
    let manifest = format!(
        r#"{{"manifest_version":2,"id":"{PLUGIN}","name":"T","version":"1.0.0","type":"SINK","executable":"sink.sh","launch_args_schema":"l.json","payload_schemas":{{"in":"i.json"}}}}"#
    );
    let schema = r#"{"type":"object","additionalProperties":false,"properties":{
        "dir":{"type":"string","x-flwrs-resource":{"type":"path"},"x-flwrs-launch":{"via":"none"}}}}"#;
    let db = s.f.plugins.service.db().sqlite_pool();
    let mut conn = db.acquire().await.unwrap();
    sqlx::query(
        "INSERT INTO plugins (id, name, version, \"type\", manifest, launch_args_schema, install_path, archive_sha256, in_schema) \
         VALUES ($1, $1, '1.0.0', 'SINK', $2, $3, $4, 'x', $5)",
    )
    .bind(PLUGIN)
    .bind(manifest)
    .bind(schema)
    .bind(plugin_scripts().to_string_lossy().into_owned())
    .bind(TEXT_SCHEMA_JSON)
    .execute(&mut *conn)
    .await
    .unwrap();
}

fn dir(s: &Setup, path: &str) -> serde_json::Value {
    let at = s.dir.path().join(path);
    json!({"launch_args": {"dir": at.to_string_lossy()}})
}

#[tokio::test]
async fn clashing_scenes_and_updates_are_refused() {
    let mut s = setup().await;
    register(&s).await;
    s.start_director(32).await;

    let a = s.enabled_scene().await;
    let first = s.node_with(&a, PLUGIN, dir(&s, "data")).await;
    s.director.reload(&a).await.unwrap();
    let status = s.status(&a).await;
    assert_eq!(status.state, SceneState::Running);
    let held = &status.nodes[0].reservations.declared;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].resource.resource_type, ResourceType::Path);
    assert!(held[0].resource.key.ends_with("data"));

    // Another scene inside that folder: it doesn't start.
    let b = s.enabled_scene().await;
    s.node_with(&b, PLUGIN, dir(&s, "data/in")).await;
    let err = s.director.reload(&b).await.unwrap_err();
    assert!(err.to_string().contains(&first), "{err}");
    let status = s.status(&b).await;
    assert_eq!(status.state, SceneState::Failed, "{status:?}");

    // An update of the running scene that clashes within it: the scene keeps
    // its graph and its nodes.
    let before = s.processes(&a).await;
    s.node_with(&a, PLUGIN, dir(&s, "data/out")).await;
    assert!(s.director.reload(&a).await.is_err());
    let status = s.status(&a).await;
    assert_eq!(status.state, SceneState::Running);
    assert!(status.failed_update.is_some(), "{status:?}");
    assert_eq!(s.processes(&a).await, before);

    // Once the first scene stops, the other one starts.
    s.f.service.set_enabled(&a, false).await.unwrap();
    s.director.reload(&a).await.unwrap();
    s.director.reload(&b).await.unwrap();
    assert_eq!(s.status(&b).await.state, SceneState::Running);
}
