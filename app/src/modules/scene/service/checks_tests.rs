//! Stored checks and states: the checker writes each scene's check and its
//! neighbours', the directors' reports become rows, the overview's
//! queries read them.

use super::tests::fixture;
use super::*;
use crate::modules::director::handle::{SceneState, SceneSummary};
use crate::storage::PageQuery;
use serde_json::json;
use std::collections::HashMap;

async fn listener_plugin(f: &super::tests::Fixture) {
    f.service
        .plugins
        .db()
        .raw()
        .execute(
            "INSERT INTO plugins (id, name, version, \"type\", manifest, launch_args_schema, in_schema, install_path, archive_sha256) VALUES ('test-listener', 'L', '1.0.0', 'SINK', ?1, ?2, ?3, '/nonexistent/test-listener', 'x')",
            flwrs_core::sqlite::args![
                r#"{"manifest_version":2,"id":"test-listener","name":"L","version":"1.0.0","type":"SINK","executable":"run","launch_args_schema":"l.json","payload_schemas":{"in":"i.json"}}"#,
                r#"{"type":"object","additionalProperties":false,"properties":{"listen":{"type":"string","default":"127.0.0.1:8080","x-flwrs-listen":true}}}"#,
                r#"{"fields":[{"key":"text","type":"STRING"}]}"#
            ],
        )
        .await
        .unwrap();
}

fn listen(at: &str) -> serde_json::Value {
    json!({"launch": "local", "launch_args": {"listen": at}})
}

async fn enable(f: &super::tests::Fixture, id: &str) {
    f.service
        .plugins
        .db()
        .raw()
        .execute(
            "UPDATE scenes SET enabled = TRUE WHERE id = ?1",
            flwrs_core::sqlite::args![id],
        )
        .await
        .unwrap();
}

/// The stored warnings about listening, by scene id.
async fn stored_clashes(f: &super::tests::Fixture) -> HashMap<String, Option<usize>> {
    let (rows, _) = f
        .service
        .overview_page(&PageQuery::new(0, 50))
        .await
        .unwrap();
    rows.into_iter()
        .map(|r| {
            let n = r.check.map(|c| {
                c.warnings
                    .iter()
                    .filter(|w| w.contains("same address"))
                    .count()
            });
            (r.scene.id, n)
        })
        .collect()
}

#[tokio::test]
async fn a_change_rechecks_the_scenes_sharing_its_keys() {
    let f = fixture().await;
    listener_plugin(&f).await;
    let a = f.scene().await;
    let b = f.scene().await;
    let c = f.scene().await;
    f.node(&a.id, "test-listener", listen("0.0.0.0:9000")).await;
    let on_b = f
        .node(&b.id, "test-listener", listen("127.0.0.1:9000"))
        .await;
    f.node(&c.id, "test-listener", listen("127.0.0.1:7000"))
        .await;
    enable(&f, &a.id).await;
    enable(&f, &b.id).await;
    enable(&f, &c.id).await;

    // Nothing stored yet; a first round checks them all.
    assert!(stored_clashes(&f).await.values().all(Option::is_none));
    assert_eq!(f.service.recheck_round(false, &[]).await.unwrap(), 3);
    let found = stored_clashes(&f).await;
    assert_eq!(found[&a.id], Some(1));
    assert_eq!(found[&b.id], Some(1));
    assert_eq!(found[&c.id], Some(0));
    // Nothing changed: nothing to do.
    assert_eq!(f.service.recheck_round(false, &[]).await.unwrap(), 0);

    // b moves to another port: b is stale, and a shares the old key.
    f.service
        .update_node(
            &b.id,
            &on_b.id,
            super::tests::node_input("test-listener", listen("127.0.0.1:9001")),
        )
        .await
        .unwrap();
    assert_eq!(f.service.recheck_round(false, &[]).await.unwrap(), 2);
    let found = stored_clashes(&f).await;
    assert_eq!((found[&a.id], found[&b.id]), (Some(0), Some(0)));

    // b moves onto c's port: c shares the new key.
    f.service
        .update_node(
            &b.id,
            &on_b.id,
            super::tests::node_input("test-listener", listen("0.0.0.0:7000")),
        )
        .await
        .unwrap();
    assert_eq!(f.service.recheck_round(false, &[]).await.unwrap(), 2);
    let found = stored_clashes(&f).await;
    assert_eq!((found[&b.id], found[&c.id]), (Some(1), Some(1)));

    // b goes: c is checked again.
    f.service.delete_scene(&b.id).await.unwrap();
    assert_eq!(f.service.recheck_round(false, &[]).await.unwrap(), 1);
    assert_eq!(stored_clashes(&f).await[&c.id], Some(0));

    // A plugin's users are rechecked when it changes.
    assert_eq!(
        f.service
            .recheck_round(false, &["test-listener".into()])
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn problems_and_states_need_attention() {
    let f = fixture().await;
    let ok = f
        .service
        .create_scene(&SceneInput::named("ok"))
        .await
        .unwrap();
    let broken = f
        .service
        .create_scene(&SceneInput::named("broken"))
        .await
        .unwrap();
    // A node whose plugin isn't here (as after an import).
    let node = f
        .node(&broken.id, "test-sink", serde_json::Value::Null)
        .await;
    f.service
        .plugins
        .db()
        .raw()
        .execute(
            "UPDATE scene_nodes SET plugin_id = 'missing-plugin' WHERE id = ?1",
            flwrs_core::sqlite::args![&node.id],
        )
        .await
        .unwrap();
    let failing = f
        .service
        .create_scene(&SceneInput::named("failing"))
        .await
        .unwrap();
    let idle = f
        .service
        .create_scene(&SceneInput::named("idle"))
        .await
        .unwrap();
    for id in [&ok.id, &broken.id, &failing.id] {
        enable(&f, id).await;
    }
    f.service.recheck_round(true, &[]).await.unwrap();

    let summary = |id: &str, state, running_nodes| SceneSummary {
        scene_id: id.into(),
        state,
        nodes: 2,
        running_nodes,
        errors: 1,
        emitted: 0,
        received: 0,
        dropped: 0,
        ..Default::default()
    };
    let mut last = HashMap::new();
    f.service
        .report_states(
            &[
                summary(&ok.id, SceneState::Running, 1),
                summary(&failing.id, SceneState::Failed, 0),
                summary(&idle.id, SceneState::Stopped, 0),
            ],
            &mut last,
            false,
        )
        .await
        .unwrap();
    let counts = f.service.state_counts().await.unwrap();
    assert_eq!(
        (
            counts.total,
            counts.running,
            counts.failed,
            counts.not_running,
            counts.disabled
        ),
        (4, 1, 1, 1, 1)
    );
    let (rows, total) = f
        .service
        .attention_page(&PageQuery::new(0, 50))
        .await
        .unwrap();
    let rows: Vec<_> = rows
        .iter()
        .map(|r| (r.scene_name.as_str(), r.level.as_str()))
        .collect();
    // Errors first, then by name.
    assert_eq!(
        rows,
        [
            ("broken", "danger"),
            ("failing", "danger"),
            ("broken", "warn"),
            ("ok", "warn"),
        ]
    );
    assert_eq!(total, 4);
    // Paged and searched.
    let (rows, total) = f
        .service
        .attention_page(&PageQuery::new(1, 1).searching("error"))
        .await
        .unwrap();
    assert_eq!((rows[0].scene_name.as_str(), total), ("failing", 2));
    let (rows, _) = f
        .service
        .attention_page(&PageQuery::new(0, 10).searching("connected"))
        .await
        .unwrap();
    assert_eq!(rows[0].reason, "1 of 2 nodes not connected");

    // The scene stops: its row goes.
    f.service
        .report_states(&[summary(&ok.id, SceneState::Running, 2)], &mut last, false)
        .await
        .unwrap();
    let counts = f.service.state_counts().await.unwrap();
    assert_eq!(
        (counts.running, counts.failed, counts.not_running),
        (1, 0, 2)
    );
    // Unchanged rows aren't written again, and a row removed behind its
    // back (another instance took the scene, then stopped it) comes back
    // only with a refresh.
    let remove = || async {
        f.service
            .conn()
            .await
            .unwrap()
            .delete_state(&ok.id, "")
            .await
            .unwrap();
    };
    remove().await;
    let running = || async { f.service.state_counts().await.unwrap().running };
    f.service
        .report_states(&[summary(&ok.id, SceneState::Running, 2)], &mut last, false)
        .await
        .unwrap();
    assert_eq!(running().await, 0, "not written: unchanged");
    f.service
        .report_states(&[summary(&ok.id, SceneState::Running, 2)], &mut last, true)
        .await
        .unwrap();
    assert_eq!(running().await, 1, "a refresh repairs it");
    // In a cluster a row is one live instance's: another doesn't take it,
    // unless its instance is gone.
    {
        let mut conn = f.service.conn().await.unwrap();
        let row = |instance: &str| crate::storage::StateRow {
            scene_id: ok.id.clone(),
            instance_id: instance.into(),
            state: "RUNNING".into(),
            level: None,
            reason: None,
        };
        let both = Some(vec!["a".to_string(), "b".to_string()]);
        assert!(
            conn.put_state(&row("b"), both.clone()).await.unwrap(),
            "taken over: \"\" isn't live"
        );
        assert!(
            !conn.put_state(&row("a"), both.clone()).await.unwrap(),
            "b's, b live"
        );
        assert!(conn.put_state(&row("b"), both).await.unwrap(), "its own");
        assert!(
            conn.put_state(&row("a"), Some(vec!["a".to_string()]))
                .await
                .unwrap(),
            "b's, b gone"
        );
        assert_eq!(conn.states_of("a").await.unwrap().len(), 1);
        assert!(
            conn.put_state(&row(""), None).await.unwrap(),
            "a single server's"
        );
    }
    // Deleting a scene takes its rows with it.
    f.service.delete_scene(&broken.id).await.unwrap();
    let (_, total) = f
        .service
        .attention_page(&PageQuery::new(0, 50))
        .await
        .unwrap();
    assert_eq!(total, 1, "failing: enabled, but not running");
}
