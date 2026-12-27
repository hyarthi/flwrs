//! One node's supervision task: launch (local) or wait (remote), the health
//! check, restarts, and the shutdown sequence.

use super::process::{PluginProcess, new_token};
use super::spec::{Launch, LocalLaunch, NodeSpec};
use crate::modules::hub::wire::DataEvent;
use crate::modules::hub::{Hub, HubEvent, LinkSender, NodeLink};
use flwrs_plugin::schema::protocol::Exit;
use serde::Serialize;
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum NodeState {
    /// Local: the process was started; waiting for its `Initialize`.
    Launching,
    /// Remote: waiting for the plugin to connect.
    Waiting,
    /// Connected and accepted by the hub.
    Running,
    /// Lost its connection; waiting for the plugin to reconnect.
    Disconnected,
    /// Local: killed or crashed; waiting to be relaunched.
    Unhealthy,
    Stopping,
    Stopped,
    /// Won't be (re)launched until the scene is reloaded: the plugin declared
    /// the wrong type, version or schemas, or hit `max_restarts`.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub(crate) struct NodeStatus {
    pub state: NodeState,
    /// Local: processes started so far.
    pub launches: u64,
    /// Local: consecutive launches that never reached `Running`.
    pub failed_launches: u64,
    pub pid: Option<u32>,
    pub last_error: Option<String>,
}

/// What a node's plugin sends that the director acts on, in the order the
/// plugin sent it: data events (sources, transforms), and its acks for events
/// the hub delivered (sinks, transforms). Keeping them in one ordered stream
/// means a transform's ack of an input is handled only after the outputs it
/// sent before it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NodeOutput {
    pub node_id: Arc<str>,
    pub item: Output,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Output {
    Event {
        conn_id: u64,
        seq: u64,
        event: DataEvent,
        size: usize,
        /// A transform output's input (0: none).
        input_seq: u64,
    },
    Acked {
        conn_id: u64,
        up_to: u64,
        seqs: Vec<u64>,
    },
    Nacked {
        conn_id: u64,
        seq: u64,
        reason: String,
        retry: bool,
    },
    /// The plugin reported an error (`ErrorEvent`).
    PluginError {
        message: String,
        details: Vec<flwrs_plugin::schema::payload::Field>,
    },
}

/// Controls one supervised node. Dropping it stops the node (in the
/// background); [`NodeHandle::stop`] stops it and waits.
pub(crate) struct NodeHandle {
    status: watch::Receiver<NodeStatus>,
    sender: LinkSender,
    stop: CancellationToken,
    /// The scene moves to another instance: a remote plugin isn't told to
    /// stop, its connection only closes, so it reconnects and follows.
    moving: Arc<std::sync::atomic::AtomicBool>,
    task: Option<JoinHandle<NodeStatus>>,
}

impl NodeHandle {
    pub(crate) fn status(&self) -> NodeStatus {
        self.status.borrow().clone()
    }

    pub(crate) fn watch(&self) -> watch::Receiver<NodeStatus> {
        self.status.clone()
    }

    /// For sending events (and `Shutdown`) to the plugin. Stays valid across
    /// relaunches.
    pub(crate) fn sender(&self) -> LinkSender {
        self.sender.clone()
    }

    /// Stops the node because its scene moves to another instance (cluster
    /// mode): as [`stop`](Self::stop), but a remote plugin gets no
    /// `Shutdown` (it would exit); its connection closes and it reconnects,
    /// to be sent where the scene runs next.
    pub(crate) async fn stop_for_move(self) -> NodeStatus {
        self.moving
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.stop().await
    }

    /// Runs the shutdown sequence and waits for it. Returns the final status.
    pub(crate) async fn stop(mut self) -> NodeStatus {
        self.stop.cancel();
        let last = self.status();
        match self.task.take() {
            Some(task) => task.await.unwrap_or(last),
            None => last,
        }
    }
}

impl Drop for NodeHandle {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Starts supervising `spec`. Data events and acks from the plugin go to `output`.
pub(crate) fn supervise(spec: NodeSpec, hub: &Hub, output: mpsc::Sender<NodeOutput>) -> NodeHandle {
    let auth = match &spec.launch {
        // A built-in node never connects: its expectation only gives the
        // node the usual handle (a token nobody is given).
        Launch::Local(_) | Launch::Builtin => crate::modules::hub::NodeAuth::local(new_token()),
        Launch::Remote { auth } => auth.clone(),
    };
    let link = hub.expect(spec.expected(auth));
    let sender = link.sender();
    let initial = NodeStatus {
        state: match spec.launch {
            Launch::Local(_) => NodeState::Launching,
            Launch::Remote { .. } => NodeState::Waiting,
            Launch::Builtin => NodeState::Running,
        },
        launches: 0,
        failed_launches: 0,
        pid: None,
        last_error: None,
    };
    let (status_tx, status_rx) = watch::channel(initial);
    let stop = CancellationToken::new();
    let moving = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let node_id: Arc<str> = spec.node_id.as_str().into();
    let supervisor = Supervisor {
        tag: spec.tag(),
        node_id: node_id.clone(),
        spec,
        link,
        output,
        pending: None,
        status: status_tx,
        stop: stop.clone(),
        moving: moving.clone(),
    };
    NodeHandle {
        status: status_rx,
        sender,
        stop,
        moving,
        task: Some(tokio::spawn(supervisor.run())),
    }
}

/// What the plugin did, as far as supervision cares (data events are
/// forwarded on the way).
#[derive(Debug)]
enum Signal {
    Connected,
    Rejected(Vec<String>),
    Exit(Exit),
    Disconnected(String),
    Stop,
}

/// How waiting for a launched process to come up ended.
enum Startup {
    Up,
    Failed(String),
    Rejected(Vec<String>),
    Stop,
}

/// How a running process's life ended.
enum Ending {
    /// The plugin sent `Exit` on its own: give it `kill_grace` to exit.
    Exited(String),
    /// Crashed, or unhealthy (didn't reconnect in time): kill it if needed.
    Lost(String),
    Rejected(Vec<String>),
    Stop,
}

struct Supervisor {
    spec: NodeSpec,
    tag: String,
    node_id: Arc<str>,
    link: NodeLink,
    output: mpsc::Sender<NodeOutput>,
    /// A data event waiting for room in `output` (kept across cancellation).
    pending: Option<NodeOutput>,
    status: watch::Sender<NodeStatus>,
    stop: CancellationToken,
    moving: Arc<std::sync::atomic::AtomicBool>,
}

impl Supervisor {
    async fn run(mut self) -> NodeStatus {
        match self.spec.launch.clone() {
            Launch::Local(launch) => self.run_local(&launch).await,
            Launch::Remote { .. } => self.run_remote().await,
            Launch::Builtin => {
                // Runs until stopped; dropping `output` then ends its router.
                self.stop.cancelled().await;
                self.set_state(NodeState::Stopped);
            }
        }
        self.status.borrow().clone()
    }

    fn update(&self, f: impl FnOnce(&mut NodeStatus)) {
        self.status.send_modify(f);
    }

    fn set_state(&self, state: NodeState) {
        self.update(|s| s.state = state);
    }

    /// The next signal from the plugin, forwarding data events meanwhile.
    /// With `stoppable`, a stop request ends the wait. Cancel-safe.
    async fn recv(&mut self, stoppable: bool) -> Signal {
        loop {
            if self.pending.is_some() {
                let permit = tokio::select! {
                    _ = self.stop.cancelled(), if stoppable => return Signal::Stop,
                    permit = self.output.reserve() => permit,
                };
                let output = self.pending.take().expect("checked above");
                match permit {
                    Ok(permit) => permit.send(output),
                    Err(_) => log::debug!("{} nobody takes events any more; dropped one", self.tag),
                }
            }
            let event = tokio::select! {
                _ = self.stop.cancelled(), if stoppable => return Signal::Stop,
                event = self.link.recv() => event,
            };
            match event {
                // The expectation was replaced: someone else supervises this node now.
                None => return Signal::Stop,
                Some(HubEvent::Event {
                    conn_id,
                    seq,
                    event,
                    size,
                    input_seq,
                }) => self.forward(Output::Event {
                    conn_id,
                    seq,
                    event,
                    size,
                    input_seq,
                }),
                Some(HubEvent::Acked {
                    conn_id,
                    up_to,
                    seqs,
                }) => self.forward(Output::Acked {
                    conn_id,
                    up_to,
                    seqs,
                }),
                Some(HubEvent::Nacked {
                    conn_id,
                    seq,
                    reason,
                    retry,
                }) => self.forward(Output::Nacked {
                    conn_id,
                    seq,
                    reason,
                    retry,
                }),
                Some(HubEvent::PluginError { message, details }) => {
                    self.forward(Output::PluginError { message, details })
                }
                Some(HubEvent::Connected { .. }) => return Signal::Connected,
                Some(HubEvent::Rejected { reasons }) => return Signal::Rejected(reasons),
                Some(HubEvent::Exit { exit, .. }) => return Signal::Exit(exit),
                Some(HubEvent::Disconnected { reason, .. }) => {
                    return Signal::Disconnected(reason);
                }
            }
        }
    }

    fn forward(&mut self, item: Output) {
        self.pending = Some(NodeOutput {
            node_id: self.node_id.clone(),
            item,
        });
    }

    // --- local ---

    async fn run_local(&mut self, launch: &LocalLaunch) {
        let timings = self.spec.timings.clone();
        let mut delay = timings.restart_delay;
        let mut has_run = false;
        loop {
            let token = new_token();
            self.link.renew_token(token.clone());
            self.update(|s| {
                s.state = NodeState::Launching;
                s.launches += 1;
                s.pid = None;
            });
            let started = Instant::now();
            let spawned = match prepare_workdir(launch).await {
                Ok(()) => PluginProcess::spawn(launch, &self.spec.node_id, &token, &self.tag)
                    .map_err(|err| format!("couldn't start {}: {err}", launch.program.display())),
                Err(err) => Err(err),
            };
            let (startup, mut process) = match spawned {
                Ok(mut process) => {
                    log::info!(
                        "{} launched plugin [{}] (pid {})",
                        self.tag,
                        self.spec.plugin_id,
                        process.pid().map_or("?".into(), |p| p.to_string())
                    );
                    self.note(
                        log::Level::Info,
                        format!(
                            "started (pid {})",
                            process.pid().map_or("?".into(), |p| p.to_string())
                        ),
                    );
                    self.update(|s| s.pid = process.pid());
                    (self.until_running(&mut process).await, Some(process))
                }
                Err(err) => (Startup::Failed(err), None),
            };

            let mut ran_for = Duration::ZERO;
            match startup {
                Startup::Up => {
                    let up_since = Instant::now();
                    has_run = true;
                    self.update(|s| {
                        s.state = NodeState::Running;
                        s.failed_launches = 0;
                    });
                    let ending = match process.as_mut() {
                        Some(process) => self.while_running(process).await,
                        None => Ending::Lost("no process".into()),
                    };
                    ran_for = up_since.elapsed();
                    match ending {
                        Ending::Stop => return self.stop_local(process).await,
                        Ending::Rejected(reasons) => {
                            return self.fail_local(process, reasons.join("; ")).await;
                        }
                        Ending::Exited(reason) => {
                            log::warn!("{} {reason}; relaunching", self.tag);
                            self.note(log::Level::Warn, format!("{reason}; relaunching"));
                            self.update(|s| s.last_error = Some(reason));
                            if let Some(process) = process.as_mut()
                                && process.wait_for(timings.kill_grace).await.is_none()
                            {
                                process.terminate(timings.kill_grace).await;
                            }
                        }
                        Ending::Lost(reason) => {
                            log::warn!("{} {reason}; relaunching", self.tag);
                            self.note(log::Level::Warn, format!("{reason}; relaunching"));
                            self.update(|s| s.last_error = Some(reason));
                            if let Some(process) = process.as_mut() {
                                process.terminate(timings.kill_grace).await;
                            }
                        }
                    }
                }
                Startup::Stop => return self.stop_local(process).await,
                Startup::Rejected(reasons) => {
                    return self.fail_local(process, reasons.join("; ")).await;
                }
                Startup::Failed(reason) => {
                    log::warn!(
                        "{} unhealthy after {} ms: {reason}",
                        self.tag,
                        started.elapsed().as_millis()
                    );
                    self.note(
                        log::Level::Warn,
                        format!(
                            "unhealthy after {} ms: {reason}",
                            started.elapsed().as_millis()
                        ),
                    );
                    if let Some(process) = process.as_mut() {
                        process.terminate(timings.kill_grace).await;
                    }
                    self.update(|s| {
                        s.failed_launches += 1;
                        s.last_error = Some(reason.clone());
                    });
                    let failed = self.status.borrow().failed_launches;
                    let limit = match timings.max_restarts {
                        // Negative (-1): try forever.
                        Some(max) => u64::try_from(max).ok(),
                        None => timings.first_run_max_restarts.filter(|_| !has_run),
                    };
                    if let Some(max) = limit
                        && failed > max
                    {
                        let reason = format!(
                            "gave up after {failed} consecutive failed launches (max_restarts = {max}); last: {reason}"
                        );
                        return self.fail_local(None, reason).await;
                    }
                }
            }

            // Wait, then relaunch.
            self.update(|s| {
                s.state = NodeState::Unhealthy;
                s.pid = None;
            });
            if let Some(backoff) = &timings.backoff
                && ran_for >= backoff.reset_after
            {
                delay = timings.restart_delay;
            }
            let wait = match &timings.backoff {
                Some(_) => jitter(delay),
                None => delay,
            };
            tokio::select! {
                _ = self.stop.cancelled() => return self.stop_local(None).await,
                _ = tokio::time::sleep(wait) => {}
            }
            if let Some(backoff) = &timings.backoff {
                delay = delay.mul_f64(backoff.multiplier).min(backoff.max_delay);
            }
        }
    }

    /// Waits for the hub to accept the launched plugin, within `init_timeout`.
    async fn until_running(&mut self, process: &mut PluginProcess) -> Startup {
        let timeout = self.spec.timings.init_timeout;
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                signal = self.recv(true) => match signal {
                    Signal::Connected => return Startup::Up,
                    Signal::Rejected(reasons) => return Startup::Rejected(reasons),
                    Signal::Stop => return Startup::Stop,
                    // Not accepted yet, so these can't be about this launch.
                    Signal::Exit(_) | Signal::Disconnected(_) => {}
                },
                status = process.wait() => {
                    return Startup::Failed(match status {
                        Ok(status) => format!("process exited ({status}) before connecting"),
                        Err(err) => format!("process lost: {err}"),
                    });
                }
                _ = &mut deadline => {
                    return Startup::Failed(format!(
                        "no Initialize within {} ms (init_timeout_ms)",
                        timeout.as_millis()
                    ));
                }
            }
        }
    }

    async fn while_running(&mut self, process: &mut PluginProcess) -> Ending {
        let reconnect_timeout = self.spec.timings.reconnect_timeout;
        let mut reconnect_deadline: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
        loop {
            let deadline = async {
                match reconnect_deadline.as_mut() {
                    Some(deadline) => deadline.await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                signal = self.recv(true) => match signal {
                    Signal::Connected => {
                        reconnect_deadline = None;
                        self.set_state(NodeState::Running);
                    }
                    Signal::Disconnected(reason) => {
                        self.update(|s| {
                            s.state = NodeState::Disconnected;
                            s.last_error = Some(reason);
                        });
                        reconnect_deadline = Some(Box::pin(tokio::time::sleep(reconnect_timeout)));
                    }
                    Signal::Exit(exit) => {
                        return Ending::Exited(format!(
                            "unexpected Exit (code {}{})",
                            exit.code().as_str_name(),
                            if exit.message.is_empty() { String::new() } else { format!(": {}", exit.message) }
                        ));
                    }
                    Signal::Rejected(reasons) => return Ending::Rejected(reasons),
                    Signal::Stop => return Ending::Stop,
                },
                status = process.wait() => {
                    return Ending::Lost(match status {
                        Ok(status) => format!("process exited ({status})"),
                        Err(err) => format!("process lost: {err}"),
                    });
                }
                _ = deadline => {
                    return Ending::Lost(format!(
                        "didn't reconnect within {} ms (reconnect_timeout_ms)",
                        reconnect_timeout.as_millis()
                    ));
                }
            }
        }
    }

    /// `Shutdown` (if connected), up to `shutdown_grace` to exit, then
    /// SIGTERM / SIGKILL.
    async fn stop_local(&mut self, mut process: Option<PluginProcess>) {
        self.set_state(NodeState::Stopping);
        let timings = self.spec.timings.clone();
        if let Some(process) = process.as_mut() {
            let mut exited = false;
            if self.link.is_connected() && self.link.shutdown("stopping").await.is_ok() {
                let deadline = tokio::time::sleep(timings.shutdown_grace);
                tokio::pin!(deadline);
                // Keep forwarding events while the plugin drains.
                exited = loop {
                    tokio::select! {
                        _ = process.wait() => break true,
                        _ = self.recv(false) => {}
                        _ = &mut deadline => break false,
                    }
                };
            }
            if !exited {
                process.terminate(timings.kill_grace).await;
            }
        }
        log::info!("{} stopped", self.tag);
        self.note(log::Level::Info, "stopped".into());
        self.update(|s| {
            s.state = NodeState::Stopped;
            s.pid = None;
        });
    }

    /// A note in the node's log book (`node_logs`), beside the server log.
    fn note(&self, level: log::Level, message: String) {
        crate::modules::node_logs::push(
            &self.spec.node_id,
            level,
            crate::modules::node_logs::Source::Supervisor,
            message,
            Default::default(),
        );
    }

    /// Marks the node `Failed` (no more launches) and waits to be stopped.
    async fn fail_local(&mut self, mut process: Option<PluginProcess>, reason: String) {
        log::error!("{} failed, not relaunching: {reason}", self.tag);
        self.note(
            log::Level::Error,
            format!("failed, not relaunching: {reason}"),
        );
        if let Some(process) = process.as_mut() {
            process.terminate(self.spec.timings.kill_grace).await;
        }
        self.update(|s| {
            s.state = NodeState::Failed;
            s.pid = None;
            s.last_error = Some(reason);
        });
        self.stop.cancelled().await;
        self.update(|s| s.state = NodeState::Stopped);
    }

    // --- remote ---

    async fn run_remote(&mut self) {
        loop {
            match self.recv(true).await {
                Signal::Connected => {
                    self.note(log::Level::Info, "connected".into());
                    self.set_state(NodeState::Running);
                }
                Signal::Disconnected(reason) => {
                    log::warn!("{} remote plugin disconnected: {reason}", self.tag);
                    self.note(log::Level::Warn, format!("disconnected: {reason}"));
                    self.update(|s| {
                        s.state = NodeState::Disconnected;
                        s.last_error = Some(reason);
                    });
                }
                Signal::Exit(exit) => {
                    let reason = format!(
                        "remote plugin sent Exit (code {}); waiting for it to reconnect",
                        exit.code().as_str_name()
                    );
                    log::warn!("{} {reason}", self.tag);
                    self.note(log::Level::Warn, reason.clone());
                    self.update(|s| {
                        s.state = NodeState::Disconnected;
                        s.last_error = Some(reason);
                    });
                }
                Signal::Rejected(reasons) => self.update(|s| {
                    s.state = NodeState::Failed;
                    s.last_error = Some(reasons.join("; "));
                }),
                Signal::Stop => break,
            }
        }
        self.set_state(NodeState::Stopping);
        let moving = self.moving.load(std::sync::atomic::Ordering::Relaxed);
        if moving {
            // Its connection closes with the link: it reconnects and is sent
            // where the scene runs next.
            log::info!("{} the scene moves: its connection closes", self.tag);
        } else if self.link.is_connected() && self.link.shutdown("stopping").await.is_ok() {
            let grace = self.spec.timings.shutdown_grace;
            let _ = tokio::time::timeout(grace, async {
                loop {
                    if let Signal::Exit(_) | Signal::Disconnected(_) = self.recv(false).await {
                        return;
                    }
                }
            })
            .await;
        }
        log::info!("{} stopped", self.tag);
        self.note(log::Level::Info, "stopped".into());
        self.set_state(NodeState::Stopped);
    }
}

/// ±10 %, so many failing nodes don't restart in lockstep.
fn jitter(delay: Duration) -> Duration {
    let random = RandomState::new().hash_one(Instant::now());
    delay.mul_f64(0.9 + (random % 2001) as f64 / 10_000.0)
}

/// Brings the node's folder up to date before a launch (links to the package,
/// `config/`), on a blocking thread.
async fn prepare_workdir(launch: &LocalLaunch) -> Result<(), String> {
    let workdir = launch.workdir.clone();
    let dir = workdir.dir.display().to_string();
    let prepare = move || super::workdir::prepare(&workdir, &|name| workdir.upload(name));
    match tokio::task::spawn_blocking(prepare).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(format!("couldn't prepare the node folder {dir}: {err}")),
        Err(err) => Err(format!("couldn't prepare the node folder {dir}: {err}")),
    }
}
