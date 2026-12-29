//! Distributed tracing: a request with a W3C `traceparent` to the HTTP
//! source, through a real server, comes out at an OpenTelemetry collector (a
//! stand-in) as spans of the caller's trace, the plugins' own among them, and
//! the HTTP sink sends the trace on.

mod common;

use common::{
    base_config, call, free_port, install, package, server_binary, start_with, wait_for_port,
};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const TRACE: u128 = 0x0af7651916cd43dd8448eb211c80319c;
const PARENT: u64 = 0xb7ad6b7169203331;

/// A request posted to the stand-in.
struct Posted {
    path: String,
    traceparent: Option<String>,
    body: Vec<u8>,
}

fn read_request(stream: &TcpStream) -> Option<Posted> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let path = line.split(' ').nth(1)?.to_string();
    let mut length = 0;
    let mut traceparent = None;
    loop {
        line.clear();
        reader.read_line(&mut line).ok()?;
        if line.trim().is_empty() {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().ok()?;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("traceparent:") {
            traceparent = Some(v.trim().to_string());
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Posted {
        path,
        traceparent,
        body,
    })
}

/// A collector's stand-in, and the HTTP sink's target: what's posted to it,
/// in order.
fn start_collector() -> (u16, mpsc::Receiver<Posted>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut stream = stream;
                while let Some(request) = read_request(&stream) {
                    let _ = tx.send(request);
                    let ok = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
                    if stream.write_all(ok).is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, rx)
}

fn count(body: &[u8], what: &[u8]) -> usize {
    body.windows(what.len()).filter(|w| *w == what).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_requests_trace_reaches_the_collector() {
    let _turn = common::turn().await;
    let work = tempfile::tempdir().unwrap();
    let packages = work.path().join("packages");
    let data = work.path().join("server");
    std::fs::create_dir_all(&data).unwrap();
    let (server_bin, zips) = std::thread::scope(|scope| {
        let server = scope.spawn(server_binary);
        let plugins = ["http_source", "debug_sink", "http_sink"].map(|p| {
            let packages = &packages;
            scope.spawn(move || package(p, packages))
        });
        let zips = plugins.map(|h| h.join().unwrap());
        (server.join().unwrap(), zips)
    });
    let (collector, posted) = start_collector();
    let port = free_port();
    let config = format!(
        "{}\n[telemetry.traces]\nendpoint = \"http://127.0.0.1:{collector}/v1/traces\"\nsample_rate = 0\n",
        base_config(port)
    );
    let server = start_with(&data, &server_bin, &config, port, &[]);
    let client = reqwest::Client::new();
    let base = server.base.clone();
    for zip in &zips {
        install(&client, &base, zip).await;
    }
    let post = |url: String, body: Option<Value>| {
        let client = client.clone();
        async move {
            let (status, answer) = call(&client, reqwest::Method::POST, &url, body).await;
            assert!(status < 300, "{url}: {status} {answer}");
            answer
        }
    };
    // Recorded for callers that record; a new trace nearly never.
    let scene = post(
        format!("{base}/scenes"),
        Some(json!({"name": "traced", "defaults": {"trace_sample_rate": 1e-12}})),
    )
    .await;
    let scene = format!("{base}/scenes/by-id/{}", scene["id"].as_str().unwrap());
    let source_port = free_port();
    let openapi = json!({
        "openapi": "3.1.0", "info": {"title": "t", "version": "1"},
        "paths": {"/in": {"post": {"responses": {"202": {"description": "Taken"}}}}},
    });
    let mut ids = vec![];
    for (name, plugin, args) in [
        (
            "entry",
            "http-source",
            json!({"listen": format!("127.0.0.1:{source_port}"), "openapi": openapi}),
        ),
        ("kept", "debug-sink", json!({})),
        ("out", "http-sink", json!({})),
    ] {
        let node = post(
            format!("{scene}/nodes"),
            Some(json!({"name": name, "plugin_id": plugin,
                        "config": {"launch": "local", "launch_args": args}})),
        )
        .await;
        ids.push(node["id"].as_str().unwrap().to_string());
    }
    post(
        format!("{scene}/edges"),
        Some(json!({"source_node_id": ids[0], "target_node_id": ids[1]})),
    )
    .await;
    let hook = json!({"mode": "replace", "rules": [
        {"target": "url", "value": format!("http://127.0.0.1:{collector}/hook")},
        {"target": "method", "value": "POST"},
    ]});
    post(
        format!("{scene}/edges"),
        Some(json!({"source_node_id": ids[0], "target_node_id": ids[2], "mapping": hook})),
    )
    .await;
    post(format!("{scene}/enable"), None).await;
    wait_for_port(source_port, "the HTTP source");

    // Accepted once the plugin is connected to the hub.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut request = TcpStream::connect(("127.0.0.1", source_port)).unwrap();
        write!(
            request,
            "POST /in HTTP/1.1\r\nhost: localhost\r\ntraceparent: 00-{TRACE:032x}-{PARENT:016x}-01\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        request.read_to_string(&mut answer).unwrap();
        if answer.starts_with("HTTP/1.1 202") {
            break;
        }
        assert!(Instant::now() < deadline, "the HTTP source: {answer:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // The hub's spans, and the plugins' own under them, all in one trace.
    let wanted = [
        "entry emit",
        "entry POST /in",
        "kept process",
        "kept deliver",
        "kept handle",
        "kept append",
        "out process",
        "out handle",
        "out POST",
    ];
    let mut spans = vec![];
    let mut sent_on = None;
    let missing = |spans: &[u8]| -> Vec<&str> {
        let names = wanted.into_iter();
        names.filter(|n| count(spans, n.as_bytes()) == 0).collect()
    };
    while sent_on.is_none() || !missing(&spans).is_empty() {
        let posted = posted
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("not exported: {:?}, {sent_on:?}", missing(&spans)));
        match posted.path.as_str() {
            "/v1/traces" => spans.extend(posted.body),
            "/hook" => sent_on = Some(posted.traceparent),
            path => panic!("posted to {path}"),
        }
    }
    // One span goes under the caller's.
    assert_eq!(count(&spans, &PARENT.to_be_bytes()), 1);
    assert_eq!(count(&spans, b"entry emit"), 1);
    // The sink sent the trace on, as recorded, from a span of its own.
    let sent_on = sent_on.flatten().expect("a traceparent");
    let parts: Vec<&str> = sent_on.split('-').collect();
    assert_eq!(parts[..2], ["00", &format!("{TRACE:032x}")], "{sent_on}");
    assert_eq!(parts[3], "01", "{sent_on}");
    let sender = u64::from_str_radix(parts[2], 16).unwrap();
    assert!(count(&spans, &sender.to_be_bytes()) >= 1, "{sent_on}");
    drop(server);
}
