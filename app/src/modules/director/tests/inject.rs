//! Injects into running scenes: events sent as a node's, one-off or from its
//! repeating presets, routed like the node's own; presets changed without a
//! restart.

use super::*;
use crate::modules::director::inject::{InjectError, InjectWhat};
use crate::modules::inject::Make;

fn values(v: serde_json::Value) -> InjectWhat {
    InjectWhat::Make(Make::Values(v))
}

#[tokio::test]
async fn injected_events_are_routed_like_the_nodes_own() {
    let mut s = setup().await;
    s.start_director(32).await;
    // Enabled once it's whole: the source emits as soon as it runs.
    let scene = s.f.scene().await.id;
    let source = s.node(&scene, "t-source").await;
    let upper = s.node(&scene, "t-upper").await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &upper).await;
    s.edge(&scene, &upper, &sink).await;

    // A scene that isn't enabled doesn't run.
    let idle = s.f.scene().await.id;
    let idle_source = s.node(&idle, "t-source").await;
    assert_eq!(
        s.director
            .inject(&idle, &idle_source, values(json!({"text": "x"})))
            .await,
        Err(InjectError::NotRunning)
    );

    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    s.wait_lines(3).await; // a, b, c
    let report = s
        .director
        .inject(&scene, &source, values(json!({"text": "hi"})))
        .await
        .unwrap();
    assert_eq!((report.targets, report.queued), (1, 1), "{report:?}");
    assert_eq!(report.payload, json!({"text": "hi"}));
    s.wait_text(&sink, |t| t == "HI").await;
    // Through the transform, as the source's: a new trace from the source.
    let line = s.lines().into_iter().find(|l| l[1] == "HI").unwrap();
    assert_eq!((line[2].as_str(), line[4].as_str()), ("2", source.as_str()));

    // As the transform's: straight to the sink, a trace of its own.
    s.director
        .inject(&scene, &upper, values(json!({"text": "direct"})))
        .await
        .unwrap();
    s.wait_text(&sink, |t| t == "direct").await;
    let line = s.lines().into_iter().find(|l| l[1] == "direct").unwrap();
    assert_eq!((line[2].as_str(), line[4].as_str()), ("1", upper.as_str()));

    // Refused: a sink, a payload that doesn't fit, a preset it doesn't have.
    assert_eq!(
        s.director
            .inject(&scene, &sink, values(json!({"text": "x"})))
            .await,
        Err(InjectError::NoOutput(sink.clone()))
    );
    assert!(matches!(
        s.director
            .inject(&scene, &source, values(json!({"nope": 1})))
            .await,
        Err(InjectError::Invalid(_))
    ));
    assert!(matches!(
        s.director
            .inject(&scene, &source, InjectWhat::Preset("nope".into()))
            .await,
        Err(InjectError::UnknownPreset(..))
    ));

    let status = s.status(&scene).await;
    let counters = |id: &str| {
        status
            .nodes
            .iter()
            .find(|n| n.node_id == id)
            .unwrap()
            .counters
            .clone()
    };
    assert_eq!(counters(&source).injected, 1);
    assert_eq!(counters(&upper).injected, 1);
    assert_eq!(counters(&source).emitted, 3, "the plugin's own only");
}

#[tokio::test]
async fn presets_repeat_and_change_without_a_restart() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let presets = |every: bool| {
        json!({"inject": [
            {"name": "once", "payload": {"text": "fixed"}},
            {"name": "tick", "payload": {"text": "tick"},
             "repeat": {"every_ms": 100, "enabled": every}},
        ]})
    };
    let source = s.node_with(&scene, "t-source", presets(true)).await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &sink).await;
    s.director.reload(&scene).await.unwrap();
    s.wait_lines(6).await;
    assert!(s.count(&sink) >= 6);
    let before = s.processes(&scene).await;

    // A saved preset, sent by name.
    let report = s
        .director
        .inject(&scene, &source, InjectWhat::Preset("once".into()))
        .await
        .unwrap();
    assert_eq!(report.payload, json!({"text": "fixed"}));
    s.wait_text(&sink, |t| t == "fixed").await;

    // The repeat turned off: no restart, and the ticks stop.
    s.f.service
        .update_node(&scene, &source, node_input("t-source", presets(false)))
        .await
        .unwrap();
    s.director.reload(&scene).await.unwrap();
    assert_eq!(s.processes(&scene).await, before, "nothing restarted");
    tokio::time::sleep(Duration::from_millis(300)).await; // in flight
    let ticks = s.count(&sink);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(s.count(&sink), ticks, "no more ticks");
    // The new presets are the ones sent by name.
    s.f.service
        .update_node(
            &scene,
            &source,
            node_input(
                "t-source",
                json!({"inject": [{"name": "new", "payload": {"text": "new"}}]}),
            ),
        )
        .await
        .unwrap();
    s.director.reload(&scene).await.unwrap();
    assert!(matches!(
        s.director
            .inject(&scene, &source, InjectWhat::Preset("once".into()))
            .await,
        Err(InjectError::UnknownPreset(..))
    ));
    s.director
        .inject(&scene, &source, InjectWhat::Preset("new".into()))
        .await
        .unwrap();
    s.wait_text(&sink, |t| t == "new").await;
    assert_eq!(s.processes(&scene).await, before, "still nothing restarted");
}

#[cfg(feature = "mapping-lua")]
#[tokio::test]
async fn scripts_make_each_send() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let source = s
        .node_with(
            &scene,
            "t-source",
            json!({"inject": [{"name": "n", "lua": "return { text = 'n' .. ctx.count }"}]}),
        )
        .await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &sink).await;
    s.director.reload(&scene).await.unwrap();
    for _ in 0..3 {
        s.director
            .inject(&scene, &source, InjectWhat::Preset("n".into()))
            .await
            .unwrap();
    }
    s.wait_text(&sink, |t| t == "n2").await;
    assert_eq!(
        texts(&s.lines(), &sink)
            .iter()
            .filter(|t| t.starts_with('n'))
            .count(),
        3
    );
    let err = s
        .director
        .inject(
            &scene,
            &source,
            InjectWhat::Make(Make::Lua("error('boom')".into())),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("boom"), "{err}");
}
