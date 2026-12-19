//! Drain-moves: a leaving scene's ingest stops and its memory queues empty
//! before it stops (the loop itself; cluster mode decides when it runs).

use super::*;
use crate::modules::director::engine::{DrainOutcome, drain};
use crate::modules::director::running::NodeReport;
use crate::modules::director::running::RunningScene;
use crate::modules::supervisor::NodeState;
use tokio::sync::oneshot;

/// A ticker feeding a sink that doesn't connect until `out.open` exists,
/// run without the engine; once the ticker has sent a few events.
async fn ticking_into_a_closed_sink(s: &mut Setup) -> (RunningScene, String, String) {
    let ctx = s.context(32).await;
    let scene = s.f.scene().await.id;
    let ticker = s.node(&scene, "t-ticker").await;
    let sink = s.node(&scene, "t-late-sink").await;
    s.edge(&scene, &ticker, &sink).await;
    let snapshot = s.f.service.snapshot(&scene).await.unwrap();
    let running = RunningScene::start(&snapshot, &ctx).await.unwrap();
    let deadline = tokio::time::Instant::now() + WAIT;
    while running.undrained() < 3 {
        assert!(tokio::time::Instant::now() < deadline, "the ticker sends");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (running, ticker, sink)
}

fn report(scene: &RunningScene, node: &str) -> NodeReport {
    scene
        .reports()
        .into_iter()
        .find(|r| r.node_id == node)
        .unwrap()
}

#[tokio::test]
async fn a_drain_stops_ingest_and_delivers_what_was_queued() {
    let mut s = setup().await;
    let (mut scene, ticker, sink) = ticking_into_a_closed_sink(&mut s).await;
    // The sink connects a little after ingest stopped.
    let gate = s.dir.path().join("out.open");
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::write(gate, "").unwrap();
    });
    let end = tokio::time::Instant::now() + WAIT;
    let outcome = drain("drain-test", &mut scene, || end, || true, None).await;
    assert_eq!(outcome, DrainOutcome::Drained);
    assert_eq!(scene.undrained(), 0);
    // The ticker stopped; everything it sent reached the sink.
    let source = report(&scene, &ticker);
    assert_eq!(source.status.state, NodeState::Stopped);
    let sent = source.counters.emitted as usize;
    assert!(sent >= 3);
    assert_eq!(s.wait_lines(sent).await.len(), sent);
    assert_eq!(s.count(&sink), sent);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(s.count(&sink), sent, "nothing more comes in");
    scene.stop().await;
}

#[tokio::test]
async fn a_drain_gives_up_at_its_deadline_or_when_the_lease_goes() {
    let mut s = setup().await;
    let (mut scene, _, _) = ticking_into_a_closed_sink(&mut s).await;
    let end = tokio::time::Instant::now() + Duration::from_millis(300);
    let outcome = drain("drain-test", &mut scene, || end, || true, None).await;
    assert_eq!(outcome, DrainOutcome::TimedOut);
    let left = scene.undrained();
    assert!(left >= 3, "still queued: {left}");
    // Ingest stays stopped: a second drain finds the same events.
    let end = tokio::time::Instant::now() + WAIT;
    let outcome = drain("drain-test", &mut scene, || end, || false, None).await;
    assert_eq!(outcome, DrainOutcome::LeaseGone);
    assert_eq!(scene.undrained(), left);
    scene.stop().await;
}

#[tokio::test]
async fn a_drain_answers_status_and_gives_way_to_a_stop() {
    let mut s = setup().await;
    let (mut scene, _, _) = ticking_into_a_closed_sink(&mut s).await;
    let (tx, mut commands) = mpsc::unbounded_channel();
    let mut backlog = std::collections::VecDeque::new();
    let (reply, status) = oneshot::channel();
    tx.send(DirectorCommand::Status {
        scene_id: "drain-test".into(),
        reply,
    })
    .unwrap();
    let (done, _) = oneshot::channel();
    let asked = tokio::spawn(async move {
        let status = status.await.unwrap().unwrap();
        tx.send(DirectorCommand::Stop {
            scene_id: "drain-test".into(),
            done: Some(done),
        })
        .unwrap();
        status
    });
    let end = tokio::time::Instant::now() + WAIT;
    let inbox = crate::modules::director::engine::Inbox {
        commands: &mut commands,
        backlog: &mut backlog,
    };
    let outcome = drain("drain-test", &mut scene, || end, || true, Some(inbox)).await;
    assert_eq!(outcome, DrainOutcome::Stopped);
    let status = asked.await.unwrap();
    assert_eq!(status.state, SceneState::Running);
    let drain = status.drain.expect("the drain shows");
    assert!(drain.pending >= 3 && drain.deadline_time > drain.start_time);
    assert!(matches!(
        backlog.pop_front(),
        Some(DirectorCommand::Stop { .. })
    ));
    scene.stop().await;
}

/// A move given up: what a drain stopped starts again (the plugin sources
/// on the next reload, tunnel sources subscribe again), and what it held
/// is delivered.
#[tokio::test]
async fn a_drain_given_up_resumes_ingest() {
    let mut s = setup().await;
    let ctx = s.context(32).await;
    let scene = s.f.scene().await.id;
    let ticker = s.node(&scene, "t-ticker").await;
    let sink = s.node(&scene, "t-late-sink").await;
    s.edge(&scene, &ticker, &sink).await;
    let exit = s
        .node_with(
            &scene,
            crate::modules::tunnel::SOURCE,
            json!({"launch_args": {"broadcast_id": "resumed"}}),
        )
        .await;
    s.edge(&scene, &exit, &sink).await;
    let snapshot = s.f.service.snapshot(&scene).await.unwrap();
    let mut running = RunningScene::start(&snapshot, &ctx).await.unwrap();
    assert_eq!(ctx.tunnels.count("resumed"), 1);
    let deadline = tokio::time::Instant::now() + WAIT;
    while running.undrained() < 3 {
        assert!(tokio::time::Instant::now() < deadline, "the ticker sends");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let end = tokio::time::Instant::now() + Duration::from_millis(200);
    let outcome = drain("drain-test", &mut running, || end, || true, None).await;
    assert_eq!(outcome, DrainOutcome::TimedOut);
    assert_eq!(
        ctx.tunnels.count("resumed"),
        0,
        "unsubscribed while draining"
    );
    let held = report(&running, &ticker).counters.emitted;

    running.resume_ingest();
    assert_eq!(
        ctx.tunnels.count_eventually("resumed", 1).await,
        1,
        "subscribed again"
    );
    running.reload(&snapshot, &ctx).await.unwrap();
    std::fs::write(s.dir.path().join("out.open"), "").unwrap();
    // The ticker runs again: more than it had sent reaches the sink.
    let lines = s.wait_lines(held as usize + 2).await;
    assert!(lines.len() > held as usize);
    assert_eq!(report(&running, &ticker).status.state, NodeState::Running);
    running.stop().await;
}
