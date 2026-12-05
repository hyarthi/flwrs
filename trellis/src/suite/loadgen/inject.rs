//! Sending events to the target's source: connections that take events from
//! one queue, and the loops (closed, open) that fill it.

use super::payload::{Event, Maker};
use super::spec::Injector;
use super::tracker::Tracker;
use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

pub struct Injectors {
    pub tx: async_channel::Sender<Event>,
    next: AtomicU64,
}

impl Injectors {
    pub fn next_bid(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }
}

/// Opens the injector's connections; each takes events from the queue.
pub async fn start(
    spec: &Injector,
    maker: Arc<Maker>,
    tracker: Arc<Tracker>,
    broker_port: Option<u16>,
) -> Result<Injectors> {
    let (tx, rx) = async_channel::bounded::<Event>(4096);
    match spec.clone() {
        Injector::Http {
            urls,
            connections,
            content_type,
        } => {
            for n in 0..connections {
                let url = urls[n as usize % urls.len()].clone();
                let (rx, maker, tracker, ct) = (
                    rx.clone(),
                    maker.clone(),
                    tracker.clone(),
                    content_type.clone(),
                );
                let conn = HttpConn::connect(&url).await?;
                tokio::spawn(http_loop(conn, url, ct, rx, maker, tracker));
            }
        }
        Injector::Ws { urls, connections } => {
            for n in 0..connections {
                let url = urls[n as usize % urls.len()].clone();
                let ws = ws_connect(&url).await?;
                tokio::spawn(ws_loop(ws, url, rx.clone(), maker.clone(), tracker.clone()));
            }
        }
        Injector::Mqtt {
            topic,
            qos,
            connections,
        } => {
            let port = broker_port.ok_or_else(|| anyhow!("the MQTT injector needs the broker"))?;
            for n in 0..connections {
                let mut o = rumqttc::MqttOptions::new(format!("bench-pub-{n}"), "127.0.0.1", port);
                o.set_max_packet_size(32 << 20, 32 << 20);
                o.set_inflight(1000);
                o.set_keep_alive(Duration::from_secs(30));
                let (client, mut events) = rumqttc::AsyncClient::new(o, 1000);
                tokio::spawn(async move { while events.poll().await.is_ok() {} });
                let (rx, maker, tracker, topic) =
                    (rx.clone(), maker.clone(), tracker.clone(), topic.clone());
                tokio::spawn(async move {
                    let qos = match qos {
                        0 => rumqttc::QoS::AtMostOnce,
                        1 => rumqttc::QoS::AtLeastOnce,
                        _ => rumqttc::QoS::ExactlyOnce,
                    };
                    while let Ok(e) = rx.recv().await {
                        let t = topic.replace("{key}", &maker.device(e.bid));
                        if client.publish(t, qos, false, maker.body(e)).await.is_err() {
                            tracker.failed(e.bid, false, "mqtt publish");
                        }
                    }
                });
            }
        }
    }
    Ok(Injectors {
        tx,
        next: AtomicU64::new(1),
    })
}

struct HttpConn {
    send: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
}

impl HttpConn {
    async fn connect(url: &str) -> Result<Self> {
        let uri: hyper::Uri = url.parse()?;
        let host = uri.host().context("no host")?;
        let port = uri.port_u16().unwrap_or(80);
        let tcp = TcpStream::connect((host, port))
            .await
            .with_context(|| format!("connecting to {url}"))?;
        tcp.set_nodelay(true)?;
        let (send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(Self { send })
    }
}

async fn http_loop(
    mut conn: HttpConn,
    url: String,
    content_type: String,
    rx: async_channel::Receiver<Event>,
    maker: Arc<Maker>,
    tracker: Arc<Tracker>,
) {
    let uri: hyper::Uri = url.parse().unwrap();
    let authority = uri.authority().map(|a| a.to_string()).unwrap_or_default();
    while let Ok(e) = rx.recv().await {
        let req = Request::post(uri.clone())
            .header("host", &authority)
            .header("content-type", &content_type)
            .body(Full::new(Bytes::from(maker.body(e))))
            .unwrap();
        let outcome = match conn.send.send_request(req).await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let _ = resp.into_body().collect().await;
                Ok(status)
            }
            Err(err) => Err(err),
        };
        match outcome {
            Ok(s) if (200..300).contains(&s) => {}
            Ok(s @ (429 | 503)) => tracker.failed(e.bid, true, &format!("http {s}")),
            Ok(s) => tracker.failed(e.bid, false, &format!("http {s}")),
            Err(err) => {
                tracker.failed(e.bid, false, &format!("http: {err}"));
                // A new connection, until one works.
                loop {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    if let Ok(c) = HttpConn::connect(&url).await {
                        conn = c;
                        break;
                    }
                }
            }
        }
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

pub async fn ws_connect(url: &str) -> Result<Ws> {
    let (ws, _) = tokio_tungstenite::connect_async(url)
        .await
        .with_context(|| format!("connecting to {url}"))?;
    if let tokio_tungstenite::MaybeTlsStream::Plain(s) = ws.get_ref() {
        let _ = s.set_nodelay(true);
    }
    Ok(ws)
}

async fn ws_loop(
    ws: Ws,
    url: String,
    rx: async_channel::Receiver<Event>,
    maker: Arc<Maker>,
    tracker: Arc<Tracker>,
) {
    let mut ws = Some(ws);
    loop {
        let Some(socket) = ws.take() else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            ws = ws_connect(&url).await.ok();
            continue;
        };
        let (mut write, mut read) = socket.split();
        // The source only ever closes (backpressure, errors): watch for it.
        let closed = Arc::new(AtomicBool::new(false));
        let refused = Arc::new(AtomicBool::new(false));
        let watch = {
            let (closed, refused) = (closed.clone(), refused.clone());
            tokio::spawn(async move {
                while let Some(m) = read.next().await {
                    match m {
                        Ok(Message::Close(Some(f))) => {
                            refused.store(f.code == CloseCode::Again, Ordering::Relaxed);
                            break;
                        }
                        Ok(Message::Close(None)) | Err(_) => break,
                        _ => {}
                    }
                }
                closed.store(true, Ordering::Relaxed);
            })
        };
        while let Ok(e) = rx.recv().await {
            let text = String::from_utf8(maker.body(e)).unwrap();
            if closed.load(Ordering::Relaxed) || write.send(Message::text(text)).await.is_err() {
                let r = refused.load(Ordering::Relaxed);
                tracker.failed(e.bid, r, if r { "ws 1013" } else { "ws closed" });
                break;
            }
        }
        watch.abort();
        if rx.is_closed() {
            return;
        }
    }
}

/// Fills the queue: closed loop (a permit per event on its way) or open
/// loop (a schedule), until `stop`.
pub async fn closed_loop(inj: Arc<Injectors>, tracker: Arc<Tracker>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        let permit = tokio::select! {
            p = tracker.permits.acquire() => p,
            _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
        };
        let Ok(p) = permit else { return };
        p.forget();
        let e = Event {
            bid: inj.next_bid(),
            bt: tracker.clock.now(),
        };
        tracker.sent(e.bid, e.bt);
        if inj.tx.send(e).await.is_err() {
            return;
        }
    }
}

/// Open loop: `rate` events a second on a fixed schedule, paced on a thread
/// of its own (short OS sleeps, then a spin for the last stretch: tokio's timer
/// rounds up to whole milliseconds). The pacer never waits on the target
/// (a full queue is a skip), so an event's time is when it's handed over
/// (or its scheduled time, if later): the pacer's own lateness isn't the
/// target's, and is reported apart (`pacing_us`). Time queued behind busy
/// connections still counts, from that hand-over.
pub fn open_loop(
    inj: Arc<Injectors>,
    tracker: Arc<Tracker>,
    rate: f64,
    stop: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_blocking(move || {
        const SPIN: Duration = Duration::from_micros(200);
        const SLICE: Duration = Duration::from_micros(500);
        let start = tracker.clock.now();
        let step = 1e9 / rate;
        let mut i: u64 = 0;
        while !stop.load(Ordering::Relaxed) {
            let next = start + (i as f64 * step) as u64;
            // Short sleeps: the OS adds slack to a long one in proportion
            // to its length (macOS coalesces timers: ms late at 100/s).
            loop {
                let wait = Duration::from_nanos(next.saturating_sub(tracker.clock.now()));
                if wait <= SPIN {
                    break;
                }
                std::thread::sleep((wait - SPIN).min(SLICE));
            }
            while tracker.clock.now() < next {
                std::hint::spin_loop();
            }
            let now = tracker.clock.now();
            let due = ((now - start) as f64 / step) as u64 + 1;
            while i < due {
                let scheduled = start + (i as f64 * step) as u64;
                i += 1;
                let at = tracker.clock.now();
                tracker.paced(at.saturating_sub(scheduled));
                let e = Event {
                    bid: inj.next_bid(),
                    bt: at.max(scheduled),
                };
                tracker.sent(e.bid, e.bt);
                if inj.tx.try_send(e).is_err() {
                    // The connections can't keep up: the generator's limit.
                    tracker.skipped();
                    tracker.failed(e.bid, false, "generator behind");
                }
            }
        }
    })
}
