//! Scene tunnels at run time: a tunnel sink's events reach the tunnel
//! sources with its broadcast id, in other scenes, through their routers.

use super::*;
use crate::modules::tunnel::{SINK, SOURCE};

fn tunnel(id: &str) -> serde_json::Value {
    json!({"launch_args": {"broadcast_id": id, "schema": {"fields": [{"key": "text", "type": "STRING"}]}}})
}

#[tokio::test]
async fn a_tunnel_carries_events_to_another_scene() {
    let mut s = setup().await;
    s.start_director(32).await;
    // The receiving scene first: events published before a source runs
    // have nobody to go to.
    let to = s.enabled_scene().await;
    let tunnel_sink_scene = s.f.scene().await.id;
    let tunnel_sink = s
        .node_with(&tunnel_sink_scene, SINK, tunnel("letters"))
        .await;
    let exit = s
        .node_with(
            &to,
            SOURCE,
            json!({"launch_args": {"broadcast_id": "letters"}}),
        )
        .await;
    let sink = s.node(&to, "t-sink").await;
    s.edge(&to, &exit, &sink).await;
    s.director.reload(&to).await.unwrap();
    let status = s.status(&to).await;
    assert_eq!(status.state, SceneState::Running, "{status:?}");

    let from = tunnel_sink_scene;
    let source = s.node(&from, "t-source").await;
    s.edge(&from, &source, &tunnel_sink).await;
    s.f.service.set_enabled(&from, true).await.unwrap();
    s.director.reload(&from).await.unwrap();

    let lines = s.wait_lines(3).await;
    assert_eq!(texts(&lines, &sink), ["a", "b", "c"]);
    for line in &lines {
        assert_eq!(line[2], "2", "source → tunnel → sink: two hops: {line:?}");
        assert_eq!(line[4], source, "the trace started in the other scene");
    }

    let report = |status: &SceneStatus, node: &str| {
        status
            .nodes
            .iter()
            .find(|n| n.node_id == node)
            .unwrap()
            .tunnel
            .clone()
            .unwrap()
    };
    let published = report(&s.status(&from).await, &tunnel_sink);
    assert_eq!((published.published, published.subscribers), (3, 1));
    let to_status = s.status(&to).await;
    let exit_report = to_status.nodes.iter().find(|n| n.node_id == exit).unwrap();
    assert_eq!(exit_report.counters.emitted, 3);
    assert_eq!(exit_report.queue.as_ref().unwrap().delivered, 3);

    // The receiving scene stops: the sink's events have nowhere to go.
    s.director.request_stop(&to);
    assert_eq!(s.status(&to).await.state, SceneState::Stopped);
    assert_eq!(report(&s.status(&from).await, &tunnel_sink).subscribers, 0);
}
