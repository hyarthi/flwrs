//! The suite's load generator: sends events to the target's sources,
//! receives them back from its sinks, and times them on one clock.
//!
//! It runs on a tokio runtime of its own, so the orchestrator's work (REST
//! calls, ssh, files) never shares threads with the pacer and receivers.
//! [`Loadgen::start`] starts the receivers (and an MQTT broker if asked) and
//! knows their ports; [`Loadgen::connect`] opens the subscribers and the
//! injector's connections once the scene runs; [`Loadgen::phase`] runs one
//! phase and answers what it measured.

mod inject;
mod payload;
mod receive;
pub mod spec;
mod tracker;

use anyhow::{Context, Result, bail};
use serde_json::json;
use spec::{Load, Phase, Receiver, Spec};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;
pub use tracker::PhaseResult;
use tracker::Tracker;

/// A moment within a phase the orchestrator is told about as it happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    MeasureStart,
    MeasureEnd,
}

pub struct Loadgen {
    rt: Option<tokio::runtime::Runtime>,
    spec: Arc<Spec>,
    tracker: Arc<Tracker>,
    broker: Option<(u16, u16)>,
    maker: Arc<payload::Maker>,
    injectors: Option<Arc<inject::Injectors>>,
    /// The receivers' and the broker's ports: `http`, `ws`, `broker`,
    /// `broker_v4`.
    pub ports: BTreeMap<String, u16>,
}

impl Drop for Loadgen {
    fn drop(&mut self) {
        // Dropping a runtime from async code panics; this doesn't wait.
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

impl Loadgen {
    /// Starts the receivers and the broker.
    pub fn start(spec: Spec) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("loadgen")
            .build()?;
        let spec = Arc::new(spec);
        let tracker = Arc::new(Tracker::new(spec.copies, spec.correlate));
        let host = spec.bind_host.clone();
        let broker = if spec.broker {
            Some(start_broker(&host)?)
        } else {
            None
        };
        let mut ports = BTreeMap::new();
        if let Some((v5, v4)) = broker {
            ports.insert("broker".into(), v5);
            ports.insert("broker_v4".into(), v4);
        }
        let offset = spec.clock_offset_ns;
        let found: Result<BTreeMap<String, u16>> = rt.block_on({
            let (spec, tracker) = (spec.clone(), tracker.clone());
            async move {
                let mut ports = BTreeMap::new();
                for r in &spec.receivers {
                    match r {
                        Receiver::Http => {
                            let p = receive::http_server(&host, tracker.clone(), offset).await?;
                            ports.insert("http".into(), p);
                        }
                        Receiver::Ws { reply_id_path } => {
                            let p = receive::ws_server(
                                &host,
                                tracker.clone(),
                                offset,
                                reply_id_path.clone(),
                            )
                            .await?;
                            ports.insert("ws".into(), p);
                        }
                        Receiver::Mqtt { filter, qos } => {
                            // rumqttc speaks 3.1.1
                            let port = broker.context("an MQTT receiver needs the broker")?.1;
                            receive::mqtt_subscriber(port, filter, *qos, tracker.clone(), offset)
                                .await?;
                        }
                        Receiver::Sse { .. } | Receiver::WsClient { .. } => {}
                    }
                }
                let timeout = Duration::from_millis(spec.timeout_ms);
                let t = tracker.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        t.sweep(timeout);
                    }
                });
                Ok(ports)
            }
        });
        ports.extend(found?);
        let maker = Arc::new(payload::Maker::new(spec.payload.clone()));
        Ok(Self {
            rt: Some(rt),
            spec,
            tracker,
            broker,
            maker,
            injectors: None,
            ports,
        })
    }

    fn handle(&self) -> tokio::runtime::Handle {
        self.rt.as_ref().expect("running").handle().clone()
    }

    /// Opens the subscribers (SSE, WebSocket clients) and the injector's
    /// connections: once the scene runs.
    pub async fn connect(&mut self) -> Result<()> {
        let (spec, tracker, maker, broker) = (
            self.spec.clone(),
            self.tracker.clone(),
            self.maker.clone(),
            self.broker,
        );
        let offset = spec.clock_offset_ns;
        let injectors = self
            .handle()
            .spawn(async move {
                for r in &spec.receivers {
                    match r {
                        Receiver::Sse { url, count } => {
                            receive::sse_clients(url, *count, tracker.clone(), offset).await?
                        }
                        Receiver::WsClient { url, count } => {
                            receive::ws_clients(url, *count, tracker.clone(), offset).await?
                        }
                        _ => {}
                    }
                }
                match &spec.injector {
                    Some(i) => Ok::<_, anyhow::Error>(Some(Arc::new(
                        inject::start(i, maker, tracker, broker.map(|b| b.1)).await?,
                    ))),
                    None => Ok(None),
                }
            })
            .await??;
        self.injectors = injectors;
        Ok(())
    }

    /// Whether events are sent (an injector), or only received.
    pub fn sends(&self) -> bool {
        self.spec.injector.is_some()
    }

    /// Runs a phase: warm-up, the measured part (`marks` hears its start and
    /// end as they happen), then the drain.
    pub async fn phase(&self, phase: Phase, marks: UnboundedSender<Mark>) -> Result<PhaseResult> {
        let tracker = self.tracker.clone();
        let injectors = self.injectors.clone();
        let handle = self.handle();
        self.handle()
            .spawn(async move {
                let stop = Arc::new(AtomicBool::new(false));
                let offered = match phase.load {
                    Load::Open { rate } => Some(rate),
                    _ => None,
                };
                let sender = match (&phase.load, &injectors) {
                    (Load::Idle, _) => None,
                    (_, None) => bail!("no injector: connect first, or use an idle phase"),
                    (Load::Closed { concurrency }, Some(i)) => {
                        tracker.set_closed(true, *concurrency);
                        Some(handle.spawn(inject::closed_loop(
                            i.clone(),
                            tracker.clone(),
                            stop.clone(),
                        )))
                    }
                    (Load::Open { rate }, Some(i)) => {
                        tracker.set_closed(false, 0);
                        Some(inject::open_loop(
                            i.clone(),
                            tracker.clone(),
                            *rate,
                            stop.clone(),
                        ))
                    }
                };
                tokio::time::sleep(Duration::from_secs_f64(phase.warmup_s)).await;
                let _ = marks.send(Mark::MeasureStart);
                tracker.start_measuring();
                tokio::time::sleep(Duration::from_secs_f64(phase.duration_s)).await;
                tracker.stop_measuring();
                let _ = marks.send(Mark::MeasureEnd);
                stop.store(true, Ordering::Relaxed);
                if let Some(s) = sender {
                    let _ = s.await;
                }
                let drain_until =
                    std::time::Instant::now() + Duration::from_secs_f64(phase.drain_s);
                while tracker.correlate
                    && tracker.measured_pending() > 0
                    && std::time::Instant::now() < drain_until
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                tracker.set_closed(false, 0);
                Ok(tracker.finish(&phase.name, offered))
            })
            .await?
    }
}

fn free_port(host: &str) -> Result<u16> {
    Ok(std::net::TcpListener::bind((host, 0))?.local_addr()?.port())
}

/// The embedded broker: MQTT 5 and 3.1.1 listeners; their ports.
fn start_broker(host: &str) -> Result<(u16, u16)> {
    let (v5, v4) = (free_port(host)?, free_port(host)?);
    let connections = json!({ "connection_timeout_ms": 60000, "max_payload_size": 33554432,
        "max_inflight_count": 1000, "dynamic_filters": true });
    let config: rumqttd::Config = serde_json::from_value(json!({
        "id": 0,
        "router": { "max_connections": 10010, "max_outgoing_packet_count": 1000,
                    "max_segment_size": 104857600, "max_segment_count": 10 },
        "v5": { "1": { "name": "v5", "listen": format!("{host}:{v5}"), "next_connection_delay_ms": 1,
                       "connections": connections } },
        "v4": { "1": { "name": "v4", "listen": format!("{host}:{v4}"), "next_connection_delay_ms": 1,
                       "connections": connections } },
    }))?;
    std::thread::spawn(move || {
        let _ = rumqttd::Broker::new(config).start();
    });
    for port in [v5, v4] {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            if std::time::Instant::now() > deadline {
                bail!("the broker didn't listen on {port}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    Ok((v5, v4))
}
