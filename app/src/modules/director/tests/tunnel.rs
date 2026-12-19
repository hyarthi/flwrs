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

/// A tunnel sink appending to a log.
fn log_tunnel(id: &str) -> serde_json::Value {
    let mut config = tunnel(id);
    config["launch_args"]["transport"] = json!({"type": "log"});
    config
}

#[tokio::test]
async fn a_log_keeps_events_for_a_source_that_starts_later() {
    let mut s = setup().await;
    s.start_director(32).await;
    // The sink's scene runs first: its events go to the log.
    let from = s.enabled_scene().await;
    let tunnel_sink = s.node_with(&from, SINK, log_tunnel("logged")).await;
    let source = s.node(&from, "t-source").await;
    s.edge(&from, &source, &tunnel_sink).await;
    s.director.reload(&from).await.unwrap();
    let report = |status: &SceneStatus, node: &str| {
        status
            .nodes
            .iter()
            .find(|n| n.node_id == node)
            .and_then(|n| n.tunnel.clone())
    };
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let r = report(&s.status(&from).await, &tunnel_sink).unwrap();
        assert_eq!(r.transport, "log");
        if r.published == 3 {
            assert_eq!(r.last_seq, Some(3), "{r:?}");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "appended: {r:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // A source from the start of the log, in a scene enabled afterwards.
    let to = s.f.scene().await.id;
    let exit = s
        .node_with(
            &to,
            SOURCE,
            json!({"launch_args": {"broadcast_id": "logged", "start_from": "earliest"}}),
        )
        .await;
    let sink = s.node(&to, "t-sink").await;
    s.edge(&to, &exit, &sink).await;
    s.f.service.set_enabled(&to, true).await.unwrap();
    s.director.reload(&to).await.unwrap();
    let lines = s.wait_lines(3).await;
    assert_eq!(texts(&lines, &sink), ["a", "b", "c"]);
    for line in &lines {
        assert_eq!(line[2], "2", "source → log → sink: two hops: {line:?}");
        assert_eq!(line[4], source, "the trace started in the other scene");
    }
    let to_status = s.status(&to).await;
    let exit_report = to_status.nodes.iter().find(|n| n.node_id == exit).unwrap();
    assert!(exit_report.queue.is_none(), "a log source has no queue");

    // Its place is kept: started again, it reads nothing twice.
    s.director.request_stop(&to);
    assert_eq!(s.status(&to).await.state, SceneState::Stopped);
    s.director.reload(&to).await.unwrap();
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = s.status(&to).await;
        if let Some(r) = report(&status, &exit)
            && r.position == Some(3)
            && r.last_seq == Some(3)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{status:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    s.director.reload(&to).await.unwrap(); // a round trip through the worker
    assert_eq!(s.lines().len(), 3, "nothing read twice");
}

#[tokio::test]
async fn a_log_source_starts_from_now_by_default() {
    let mut s = setup().await;
    s.start_director(32).await;
    let from = s.enabled_scene().await;
    let tunnel_sink = s.node_with(&from, SINK, log_tunnel("fresh")).await;
    let source = s.node(&from, "t-source").await;
    s.edge(&from, &source, &tunnel_sink).await;
    s.director.reload(&from).await.unwrap();
    let deadline = tokio::time::Instant::now() + WAIT;
    while s
        .status(&from)
        .await
        .nodes
        .iter()
        .find(|n| n.node_id == tunnel_sink)
        .and_then(|n| n.tunnel.as_ref())
        .is_none_or(|t| t.published < 3)
    {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let to = s.enabled_scene().await;
    let exit = s
        .node_with(
            &to,
            SOURCE,
            json!({"launch_args": {"broadcast_id": "fresh"}}),
        )
        .await;
    let sink = s.node(&to, "t-sink").await;
    s.edge(&to, &exit, &sink).await;
    s.director.reload(&to).await.unwrap();
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = s.status(&to).await;
        let r = status
            .nodes
            .iter()
            .find(|n| n.node_id == exit)
            .and_then(|n| n.tunnel.clone());
        if r.as_ref().is_some_and(|r| r.position == Some(3)) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{status:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    s.director.reload(&to).await.unwrap();
    assert!(s.lines().is_empty(), "what came before isn't read");
}
