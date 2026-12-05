//! Receiving events back from the target's sinks: servers the sinks send
//! to, a subscriber on the broker, and subscribers of the push sinks.

use super::payload;
use super::tracker::Tracker;
use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Empty, Full};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

/// Hands an arrival to the tracker.
pub fn record(tracker: &Tracker, offset_ns: i64, bytes: &[u8]) {
    match payload::read(bytes, &tracker.clock, offset_ns) {
        Some((Some(bid), sent)) if tracker.correlate => tracker.arrived(bid, sent),
        Some((_, sent)) if !tracker.correlate => tracker.arrived(0, sent),
        Some(_) => tracker.error("arrival without an id"),
        None => tracker.error("arrival that isn't JSON"),
    }
}

/// An HTTP server: each request's body is an arrival; answered 200.
pub async fn http_server(host: &str, tracker: Arc<Tracker>, offset: i64) -> Result<u16> {
    let listener = TcpListener::bind((host, 0)).await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let _ = tcp.set_nodelay(true);
            let tracker = tracker.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let tracker = tracker.clone();
                    async move {
                        if let Ok(body) = req.into_body().collect().await {
                            record(&tracker, offset, &body.to_bytes());
                        }
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"{}"))))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });
    Ok(port)
}

/// A WebSocket server: each message is an arrival; with `reply_id_path`,
/// answered with the message's id at that path.
pub async fn ws_server(
    host: &str,
    tracker: Arc<Tracker>,
    offset: i64,
    reply_id_path: Option<String>,
) -> Result<u16> {
    let listener = TcpListener::bind((host, 0)).await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let _ = tcp.set_nodelay(true);
            let (tracker, reply) = (tracker.clone(), reply_id_path.clone());
            tokio::spawn(async move {
                let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                    return;
                };
                let (mut write, mut read) = ws.split();
                while let Some(Ok(m)) = read.next().await {
                    let bytes: Bytes = match m {
                        Message::Text(t) => Bytes::copy_from_slice(t.as_bytes()),
                        Message::Binary(b) => b,
                        Message::Close(_) => break,
                        _ => continue,
                    };
                    record(&tracker, offset, &bytes);
                    if let Some(path) = &reply {
                        let id = serde_json::from_slice::<Value>(&bytes)
                            .ok()
                            .and_then(|v| at_path(&v, path).cloned())
                            .unwrap_or(Value::Null);
                        let answer = nest(path, id).to_string();
                        if write.send(Message::text(answer)).await.is_err() {
                            break;
                        }
                    }
                }
            });
        }
    });
    Ok(port)
}

fn at_path<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(v, |v, k| v.get(k))
}

fn nest(path: &str, id: Value) -> Value {
    path.rsplit('.')
        .fold(id, |inner, k| serde_json::json!({ k: inner }))
}

/// A subscriber on the embedded broker.
pub async fn mqtt_subscriber(
    broker_port: u16,
    filter: &str,
    qos: u8,
    tracker: Arc<Tracker>,
    offset: i64,
) -> Result<()> {
    let mut o = rumqttc::MqttOptions::new("bench-sub", "127.0.0.1", broker_port);
    o.set_max_packet_size(32 << 20, 32 << 20);
    o.set_keep_alive(Duration::from_secs(30));
    o.set_inflight(1000);
    let (client, mut events) = rumqttc::AsyncClient::new(o, 1000);
    let q = match qos {
        0 => rumqttc::QoS::AtMostOnce,
        1 => rumqttc::QoS::AtLeastOnce,
        _ => rumqttc::QoS::ExactlyOnce,
    };
    client.subscribe(filter, q).await?;
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _client = client;
        let mut ready = Some(ready_tx);
        loop {
            match events.poll().await {
                Ok(rumqttc::Event::Incoming(rumqttc::Packet::SubAck(_))) => {
                    if let Some(r) = ready.take() {
                        let _ = r.send(());
                    }
                }
                Ok(rumqttc::Event::Incoming(rumqttc::Packet::Publish(p))) => {
                    record(&tracker, offset, &p.payload);
                }
                Ok(_) => {}
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(10), ready_rx)
        .await
        .context("the subscription wasn't acknowledged")??;
    Ok(())
}

/// SSE subscribers: each `data:` line is an arrival.
pub async fn sse_clients(url: &str, count: u32, tracker: Arc<Tracker>, offset: i64) -> Result<()> {
    let uri: hyper::Uri = url.parse()?;
    let host = uri.host().context("no host")?.to_string();
    let port = uri.port_u16().unwrap_or(80);
    let authority = uri.authority().map(|a| a.to_string()).unwrap_or_default();
    for _ in 0..count {
        let tcp = TcpStream::connect((host.as_str(), port))
            .await
            .with_context(|| format!("connecting to {url}"))?;
        tcp.set_nodelay(true)?;
        let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::get(uri.clone())
            .header("host", &authority)
            .header("accept", "text/event-stream")
            .body(Empty::<Bytes>::new())?;
        let resp = send.send_request(req).await?;
        if !resp.status().is_success() {
            return Err(anyhow!("{url}: {}", resp.status()));
        }
        let tracker = tracker.clone();
        tokio::spawn(async move {
            let _send = send;
            let mut body = resp.into_body();
            let mut buf: Vec<u8> = Vec::new();
            while let Some(Ok(frame)) = body.frame().await {
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                buf.extend_from_slice(&data);
                while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=nl).collect();
                    if let Some(d) = line.strip_prefix(b"data:") {
                        let d = d.strip_prefix(b" ").unwrap_or(d);
                        let d = d.strip_suffix(b"\n").unwrap_or(d);
                        let d = d.strip_suffix(b"\r").unwrap_or(d);
                        record(&tracker, offset, d);
                    }
                }
            }
            tracker.error("an SSE stream ended");
        });
    }
    Ok(())
}

/// WebSocket subscribers: each message is an arrival.
pub async fn ws_clients(url: &str, count: u32, tracker: Arc<Tracker>, offset: i64) -> Result<()> {
    for _ in 0..count {
        let ws = super::inject::ws_connect(url).await?;
        let tracker = tracker.clone();
        tokio::spawn(async move {
            let (_write, mut read) = ws.split();
            while let Some(Ok(m)) = read.next().await {
                match m {
                    Message::Text(t) => record(&tracker, offset, t.as_bytes()),
                    Message::Binary(b) => record(&tracker, offset, &b),
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            tracker.error("a WebSocket subscriber was closed");
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_carry_the_id_at_its_path() {
        let v = serde_json::json!({"meta": {"rid": "a1"}, "bid": 1});
        let id = at_path(&v, "meta.rid").cloned().unwrap();
        assert_eq!(
            nest("meta.rid", id),
            serde_json::json!({"meta": {"rid": "a1"}})
        );
    }
}
