//! Distributed tracing: the spans the hub records for a scene's events.

use super::*;
use crate::modules::telemetry::traces::testing;
use crate::modules::telemetry::traces::{Attr, Span, SpanKind};
use crate::modules::tunnel::{SINK, SOURCE};
use std::collections::HashSet;

/// A scene (not enabled yet) recording `rate` of its traces.
async fn traced_scene(s: &Setup, rate: f64) -> String {
    let scene = s.f.scene().await.id;
    let input = crate::modules::scene::service::SceneInput {
        name: "traced".into(),
        defaults: crate::modules::node_config::SceneDefaults {
            trace_sample_rate: Some(rate),
            ..Default::default()
        },
        ..Default::default()
    };
    s.f.service.update_scene(&scene, &input).await.unwrap();
    scene
}

async fn start(s: &Setup, scene: &str) {
    s.f.service.set_enabled(scene, true).await.unwrap();
    s.director.reload(scene).await.unwrap();
}

/// The scene's spans, once there are `n`.
async fn spans(scene: &str, n: usize) -> Vec<Span> {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let spans = testing::of_scene(scene);
        if spans.len() >= n {
            return spans;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{} of {n} spans: {spans:#?}",
            spans.len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn text<'a>(span: &'a Span, key: &str) -> &'a str {
    match span.attrs.iter().find(|(k, _)| *k == key) {
        Some((_, Attr::Text(v))) => v,
        other => panic!("{key}: {other:?}"),
    }
}

fn of_node<'a>(spans: &'a [Span], node: &str) -> Vec<&'a Span> {
    spans
        .iter()
        .filter(|s| text(s, "node.id") == node)
        .collect()
}

/// A source's span, or a node's of its handling of an event.
fn hop(span: &Span) -> bool {
    matches!(what(span), "emit" | "process")
}

/// A span's name without its node's.
fn what(span: &Span) -> &str {
    span.name.split_once(' ').unwrap().1
}

/// The spans under `parent`, by what they're about, in order.
fn named<'a>(spans: &'a [Span], parent: &Span) -> Vec<(&'a str, &'a Span)> {
    let mut under: Vec<_> = spans
        .iter()
        .filter(|s| s.parent == parent.id && s.trace == parent.trace)
        .map(|s| (what(s), s))
        .collect();
    under.sort_by_key(|(_, s)| (s.start, s.end));
    under
}

#[tokio::test]
async fn a_pipelines_spans_hang_together() {
    testing::install();
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = traced_scene(&s, 1.0).await;
    let source = s.node(&scene, "t-source").await;
    let upper = s.node(&scene, "t-upper").await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &upper).await;
    s.edge(&scene, &upper, &sink).await;
    start(&s, &scene).await;

    let lines = s.wait_lines(3).await;
    // Per event: the source's; per hop: process, queue, deliver, handle;
    // the transform's outputs sent.
    let spans = spans(&scene, 30).await;
    assert_eq!(spans.len(), 30, "{spans:#?}");
    let traces: HashSet<u128> = spans.iter().map(|s| s.trace).collect();
    assert_eq!(traces.len(), 3);
    for line in &lines {
        let id = ulid::Ulid::from_string(&line[3]).unwrap().0;
        assert!(traces.contains(&id), "the event's trace id: {line:?}");
    }
    for trace in traces {
        let one = |node: &str| {
            *of_node(&spans, node)
                .iter()
                .find(|s| s.trace == trace && hop(s))
                .unwrap()
        };
        let (a, b, c) = (one(&source), one(&upper), one(&sink));
        assert_eq!(
            (a.kind, b.kind, c.kind),
            (SpanKind::Producer, SpanKind::Consumer, SpanKind::Consumer)
        );
        assert_eq!((a.parent, b.parent, c.parent), (0, a.id, b.id));
        for span in [b, c] {
            assert_eq!(span.error, None);
            let within = named(&spans, span);
            let one = |what| match &within[..] {
                all if all.iter().filter(|(w, _)| *w == what).count() == 1 => {
                    all.iter().find(|(w, _)| *w == what).unwrap().1
                }
                _ => panic!("{what}: {within:#?}"),
            };
            let (queue, deliver) = (one("queue"), one("deliver"));
            assert_eq!(text(queue, "queue.type"), "memory");
            assert!(queue.end <= deliver.start && deliver.end <= span.end);
            // What the plugin did with it goes under its delivery.
            let handled = named(&spans, deliver);
            assert_eq!(handled[0].0, "handle", "{handled:?}");
        }
        // The transform's output is queued while its input is with it.
        assert!(b.start <= c.start && c.start <= b.end, "{b:?} {c:?}");
    }
}

#[tokio::test]
async fn nothing_is_recorded_at_rate_zero() {
    testing::install();
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = traced_scene(&s, 0.0).await;
    let source = s.node(&scene, "t-source").await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &sink).await;
    start(&s, &scene).await;
    s.wait_lines(3).await;
    s.director.request_stop(&scene);
    assert_eq!(s.status(&scene).await.state, SceneState::Stopped);
    assert!(testing::of_scene(&scene).is_empty());
}

#[tokio::test]
async fn refusals_dead_letters_and_mapping_errors_are_in_the_trace() {
    testing::install();
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = traced_scene(&s, 1.0).await;
    let source = s.node(&scene, "t-source").await;
    let failing = s
        .node_with(
            &scene,
            "t-failing-sink",
            json!({"runtime": {"delivery": {"retry_delay_ms": 10, "max_attempts": 2}}}),
        )
        .await;
    s.edge(&scene, &source, &failing).await;
    let unmapped = s.node(&scene, "t-sink").await;
    s.f.service
        .create_edge(
            &scene,
            edge_input(
                &source,
                &unmapped,
                json!({"rules": [{"target": "text", "source": "text", "decode": "json"}]}),
            ),
        )
        .await
        .unwrap();
    start(&s, &scene).await;

    // Per event: the source's, the failed mapping's and the failing sink's.
    // The failing sink's: process, and twice queue, deliver, handle.
    let spans = spans(&scene, 27).await;
    for span in of_node(&spans, &failing).into_iter().filter(|s| hop(s)) {
        let steps = named(&spans, span);
        let names: Vec<&str> = steps.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, ["queue", "deliver", "queue", "deliver"]);
        for (_, step) in steps.iter().filter(|(n, _)| *n == "deliver") {
            assert!(step.error.as_deref().unwrap().contains("never"));
            let [(_, handled)] = named(&spans, step)[..] else {
                panic!("{spans:#?}")
            };
            assert!(handled.error.is_some());
        }
        assert!(span.error.as_deref().unwrap().contains("never"), "{span:?}");
    }
    let roots = of_node(&spans, &source);
    let (failed, roots): (Vec<&Span>, Vec<&Span>) =
        roots.iter().partition(|s| s.kind == SpanKind::Internal);
    assert_eq!((failed.len(), roots.len()), (3, 3));
    for span in failed {
        assert!(span.name.ends_with(" map"), "{span:?}");
        assert!(span.error.is_some());
        assert_eq!(text(span, "target.node.id"), unmapped);
        assert!(roots.iter().any(|r| r.id == span.parent));
    }
}

/// One trace through a tunnel, pushed or from a log: the source's spans in
/// the other scene hang under the sink's.
async fn through_a_tunnel(transport: serde_json::Value) {
    testing::install();
    let mut s = setup().await;
    s.start_director(32).await;
    let id = format!("traced-{}", ulid::Ulid::generate());
    let to = traced_scene(&s, 1.0).await;
    let from = traced_scene(&s, 1.0).await;
    let entry = s
        .node_with(
            &from,
            SINK,
            json!({"launch_args": {
                "broadcast_id": id,
                "schema": {"fields": [{"key": "text", "type": "STRING"}]},
                "transport": transport,
            }}),
        )
        .await;
    let exit = s
        .node_with(
            &to,
            SOURCE,
            json!({"launch_args": {"broadcast_id": id, "start_from": "earliest"}}),
        )
        .await;
    let sink = s.node(&to, "t-sink").await;
    s.edge(&to, &exit, &sink).await;
    start(&s, &to).await;
    let source = s.node(&from, "t-source").await;
    s.edge(&from, &source, &entry).await;
    start(&s, &from).await;

    let sent = spans(&from, 6).await;
    // The tunnel source's, and the sink's process, queue, deliver, handle.
    let received = spans(&to, 15).await;
    let ids = |spans: &[Span], node: &str| -> HashMap<u128, (u64, u64)> {
        of_node(spans, node)
            .iter()
            .filter(|s| hop(s))
            .map(|s| (s.trace, (s.id, s.parent)))
            .collect()
    };
    let (entry, exit, sink) = (
        ids(&sent, &entry),
        ids(&received, &exit),
        ids(&received, &sink),
    );
    assert_eq!((entry.len(), exit.len(), sink.len()), (3, 3, 3));
    for (trace, (id, parent)) in &sink {
        assert_eq!(*parent, exit[trace].0);
        assert_eq!(exit[trace].1, entry[trace].0);
        assert_ne!(*id, entry[trace].0);
    }
}

#[tokio::test]
async fn a_trace_goes_through_a_push_tunnel() {
    through_a_tunnel(json!({"type": "push"})).await;
}

#[tokio::test]
async fn a_trace_goes_through_a_tunnel_log() {
    through_a_tunnel(json!({"type": "log"})).await;
}
