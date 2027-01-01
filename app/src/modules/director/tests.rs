//! Director tests: real scenes (through the scene service) running real
//! plugin processes. The plugins are this test binary, re-run as children in
//! a chosen mode, built on the Rust SDK.

mod blobs;
mod catch;
mod dedup;
mod drain;
mod groups;
mod inject;
mod partition;
mod preflight;
mod reservations;
mod stores;
mod tracing;
mod tunnel;

use super::engine::Engine;
use super::handle::{DirectorCommand, DirectorHandle, SceneState, SceneStatus};
use super::queue::{Budget, SpillShared};
use super::running::Context;
use crate::modules::hub::{Hub, HubConfig};
use crate::modules::scene::service::tests::{Fixture, edge_input, fixture, node_input};
use flwrs_plugin::plugin::core::InboundEvent;
use flwrs_plugin::plugin::core::{
    ConnectionConfig, FieldDefinition, InitializeRequest, SchemaDefinition,
};
use flwrs_plugin::plugin::error::{
    InitializeError, ShutdownError, SinkError, SourceError, TransformError,
};
use flwrs_plugin::schema::payload::{
    Field, FieldValue, PluginPayload, field_type, field_value::Value,
};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const WAIT: Duration = Duration::from_secs(15);
const CHILD_TEST: &str = "modules::director::tests::test_plugin";
const MODE_ENV: &str = "FLWRS_TEST_PLUGIN";
const ARGS_ENV: &str = "FLWRS_TEST_ARGS";
const OUT_ENV: &str = "FLWRS_TEST_OUT";
const TEXT_SCHEMA_JSON: &str = r#"{"fields":[{"key":"text","type":"STRING"}]}"#;

// --- the test plugins (child processes) ---

fn text_schema() -> SchemaDefinition {
    SchemaDefinition::new().add_field(
        FieldDefinition::new()
            .with_key("text".into())
            .with_type(field_type::Enum::String),
    )
}

fn text_of(payload: &PluginPayload) -> String {
    payload
        .fields
        .first()
        .and_then(|f| f.value.as_ref())
        .and_then(|v| match &v.value {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

fn text_payload(text: &str) -> PluginPayload {
    PluginPayload {
        fields: vec![Field {
            key: "text".into(),
            value: Some(FieldValue {
                value: Some(Value::String(text.into())),
            }),
        }],
    }
}

/// Emits `a`, `b`, `c`, then is done.
struct Letters(Option<flwrs_plugin::source::local_sink::LocalSink>);

impl flwrs_plugin::source::plugin::Source for Letters {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
        sink: flwrs_plugin::source::local_sink::LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        self.0 = Some(sink);
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version("1.0.0".into())
            .with_out_schema(text_schema()))
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        "1.0.0".into()
    }
    async fn run(&self) -> Result<(), SourceError> {
        for text in ["a", "b", "c"] {
            self.0.as_ref().unwrap().emit(text_payload(text)).await?;
        }
        Ok(())
    }
}

/// Emits `t1`, `t2`, … every 50 ms until it's stopped.
struct Ticker(Option<flwrs_plugin::source::local_sink::LocalSink>);

impl flwrs_plugin::source::plugin::Source for Ticker {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
        sink: flwrs_plugin::source::local_sink::LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        self.0 = Some(sink);
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version("1.0.0".into())
            .with_out_schema(text_schema()))
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        "1.0.0".into()
    }
    async fn run(&self) -> Result<(), SourceError> {
        for n in 1.. {
            self.0
                .as_ref()
                .unwrap()
                .emit(text_payload(&format!("t{n}")))
                .await?;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }
}

/// Upper-cases (`upper`) or passes events through unchanged (`pass`).
struct Mapper {
    upper: bool,
}

impl flwrs_plugin::transform::plugin::Transform for Mapper {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
        _: flwrs_plugin::transform::local_sink::LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version("1.0.0".into())
            .with_in_schema(text_schema())
            .with_out_schema(text_schema()))
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        "1.0.0".into()
    }
    fn process_event(&mut self, event: InboundEvent) -> Result<Vec<PluginPayload>, TransformError> {
        let text = text_of(&event.payload);
        let text = if self.upper {
            text.to_uppercase()
        } else {
            text
        };
        // The hub ties the output to its input (and so to its trace).
        Ok(vec![text_payload(&text)])
    }
}

/// Appends `node text hops trace origin attempt partition_hash` (`-`
/// without one) for each event to a file.
struct Collector {
    id: String,
    out: PathBuf,
    misbehave: Misbehave,
}

#[derive(Clone, Copy, PartialEq)]
enum Misbehave {
    No,
    /// Rejects every event's first delivery (retryable).
    FailFirst,
    /// Rejects every delivery (retryable).
    FailAlways,
    /// Exits (without acking) on its first event, the first time it runs.
    CrashOnce,
    /// Rejects (retryable) every event until the file `out.open` exists.
    Gated,
}

impl flwrs_plugin::sink::plugin::Sink for Collector {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version("1.0.0".into())
            .with_in_schema(text_schema()))
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        "1.0.0".into()
    }
    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
        use std::io::Write;
        match self.misbehave {
            Misbehave::FailFirst if event.attempt == 1 => {
                return Err(SinkError::retryable("not yet"));
            }
            Misbehave::FailAlways => return Err(SinkError::retryable("never")),
            Misbehave::Gated if !self.out.with_extension("open").exists() => {
                return Err(SinkError::retryable("closed"));
            }
            Misbehave::CrashOnce => {
                let marker = self.out.with_extension("crashed");
                if !marker.exists() {
                    std::fs::write(&marker, "").unwrap();
                    std::process::exit(1);
                }
            }
            _ => {}
        }
        let meta = event.metadata.clone().unwrap_or_default();
        let line = format!(
            "{} {} {} {} {} {} {}\n",
            self.id,
            text_of(&event.payload),
            meta.hops,
            meta.trace_id,
            meta.origin_node_id,
            event.attempt,
            meta.partition_hash
                .map_or_else(|| "-".to_string(), |h| h.to_string())
        );
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.out)
            .map_err(SinkError::new)?;
        file.write_all(line.as_bytes()).map_err(SinkError::new)
    }
}

/// Runs only as a child of the tests below.
#[tokio::test]
#[ignore = "runs as a child process of the director tests"]
async fn test_plugin() {
    let (Ok(mode), Ok(args)) = (std::env::var(MODE_ENV), std::env::var(ARGS_ENV)) else {
        return;
    };
    let args: Vec<&str> = args.split_whitespace().collect();
    let arg = |name: &str| {
        let i = args.iter().position(|a| *a == name).unwrap();
        args[i + 1].to_string()
    };
    let id = arg("--id");
    let connection = ConnectionConfig::new(arg("--host"), arg("--port").parse().unwrap());
    let result = match mode.as_str() {
        "source" => {
            use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};
            let config = SourceRunnerConfig {
                plugin_id: id,
                log_level: LogLevel::Info,
                hub_connection: connection,
            };
            SourceRunner::initialize(Letters(None), config)
                .await
                .unwrap()
                .run()
                .await
        }
        "ticker" => {
            use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};
            let config = SourceRunnerConfig {
                plugin_id: id,
                log_level: LogLevel::Info,
                hub_connection: connection,
            };
            SourceRunner::initialize(Ticker(None), config)
                .await
                .unwrap()
                .run()
                .await
        }
        "upper" | "pass" => {
            use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
            let config = TransformRunnerConfig::new(id, LogLevel::Info, connection);
            let mapper = Mapper {
                upper: mode == "upper",
            };
            TransformRunner::initialize(mapper, config)
                .await
                .unwrap()
                .run()
                .await
        }
        "sink" | "flaky-sink" | "failing-sink" | "crash-sink" | "gated-sink" | "late-sink" => {
            use flwrs_plugin::sink::runner::{SinkRunner, SinkRunnerConfig};
            let out: PathBuf = std::env::var(OUT_ENV).unwrap().into();
            if mode == "late-sink" {
                // Doesn't connect until the file `out.open` exists, so its
                // events wait in its queue meanwhile.
                while !out.with_extension("open").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            let collector = Collector {
                id: id.clone(),
                out,
                misbehave: match mode.as_str() {
                    "flaky-sink" => Misbehave::FailFirst,
                    "failing-sink" => Misbehave::FailAlways,
                    "crash-sink" => Misbehave::CrashOnce,
                    "gated-sink" => Misbehave::Gated,
                    _ => Misbehave::No,
                },
            };
            let config = SinkRunnerConfig::new(id, LogLevel::Info, connection);
            SinkRunner::initialize(collector, config)
                .await
                .unwrap()
                .run()
                .await
        }
        other => panic!("unknown mode {other}"),
    };
    result.unwrap();
}

// --- test setup ---

struct Setup {
    f: Fixture,
    hub_addr: Option<std::net::SocketAddr>,
    dir: tempfile::TempDir,
    director: DirectorHandle,
    stop: CancellationToken,
    engine: Option<JoinHandle<()>>,
    hub_stop: CancellationToken,
    /// The node queues' stores (default: the built-in one in `<dir>/spool`).
    queue_stores: Option<super::queue::QueueStores>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        self.stop.cancel();
        self.hub_stop.cancel();
    }
}

/// The test plugins' launch scripts: one per mode, shared by every test of
/// this binary and kept between runs, in a folder named after the binary.
///
/// A new executable's first run can be slow (the OS may check it first): ten
/// fresh scripts per test would add up. Stable scripts pay that once. A
/// script finds its test's output file from its working directory, the node
/// folder `<test dir>/nodes/<scene>/<node>` (see `start_director`).
fn plugin_scripts() -> &'static Path {
    use std::os::unix::fs::PermissionsExt;
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let exe = std::env::current_exe().unwrap();
        let tag = &sha256::digest(exe.to_string_lossy().as_bytes())[..16];
        let dir = std::env::temp_dir().join(format!("flwrs-director-test-plugins-{tag}"));
        std::fs::create_dir_all(&dir).unwrap();
        for (_, _, mode, _) in PLUGINS {
            let path = dir.join(format!("{mode}.sh"));
            let script = format!(
                "#!/bin/sh\n[ -n \"$WARM_UP\" ] && exit 0\n{MODE_ENV}='{mode}' {OUT_ENV}=\"$PWD/../../../out.txt\" {ARGS_ENV}=\"$*\" exec '{}' {CHILD_TEST} --exact --ignored --test-threads=1\n",
                exe.display()
            );
            // Rewritten only when it changes (a new file is scanned again);
            // atomically, as another run of this binary may be reading it.
            if std::fs::read_to_string(&path).ok().as_deref() != Some(script.as_str()) {
                let partial = dir.join(format!(".{mode}.{}", std::process::id()));
                std::fs::write(&partial, &script).unwrap();
                std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755)).unwrap();
                std::fs::rename(&partial, &path).unwrap();
            }
            // Its first run here, not in a test.
            assert!(
                std::process::Command::new(&path)
                    .env("WARM_UP", "1")
                    .status()
                    .unwrap()
                    .success()
            );
        }
        dir
    })
}

/// The test plugins: id, type, mode, payload schemas.
const PLUGINS: [(&str, &str, &str, &str); 10] = [
    ("t-source", "SOURCE", "source", r#"{"out":"o.json"}"#),
    ("t-ticker", "SOURCE", "ticker", r#"{"out":"o.json"}"#),
    (
        "t-upper",
        "TRANSFORM",
        "upper",
        r#"{"in":"i.json","out":"o.json"}"#,
    ),
    (
        "t-pass",
        "TRANSFORM",
        "pass",
        r#"{"in":"i.json","out":"o.json"}"#,
    ),
    ("t-sink", "SINK", "sink", r#"{"in":"i.json"}"#),
    ("t-flaky-sink", "SINK", "flaky-sink", r#"{"in":"i.json"}"#),
    (
        "t-failing-sink",
        "SINK",
        "failing-sink",
        r#"{"in":"i.json"}"#,
    ),
    ("t-crash-sink", "SINK", "crash-sink", r#"{"in":"i.json"}"#),
    ("t-gated-sink", "SINK", "gated-sink", r#"{"in":"i.json"}"#),
    ("t-late-sink", "SINK", "late-sink", r#"{"in":"i.json"}"#),
];

/// Registers the test plugins (`PLUGINS`), their scripts in
/// [`plugin_scripts`]. Their output goes to `<dir>/out.txt`.
async fn register_plugins(f: &Fixture, _dir: &Path) {
    let scripts = plugin_scripts();
    let db = f.plugins.service.db().raw();
    for (id, plugin_type, mode, schemas) in PLUGINS {
        let script = format!("{mode}.sh");
        let manifest = format!(
            r#"{{"manifest_version":1,"id":"{id}","name":"{id}","version":"1.0.0","type":"{plugin_type}","executable":"{script}","payload_schemas":{schemas}}}"#
        );
        let has_in = plugin_type != "SOURCE";
        let has_out = plugin_type != "SINK";
        db.execute(
        "INSERT INTO plugins (id, name, version, \"type\", manifest, install_path, archive_sha256, in_schema, out_schema) \
             VALUES (?1, ?1, '1.0.0', ?2, ?3, ?4, 'x', ?5, ?6)",
        flwrs_core::sqlite::args![id, plugin_type, manifest, scripts.to_string_lossy().into_owned(), has_in.then_some(TEXT_SCHEMA_JSON), has_out.then_some(TEXT_SCHEMA_JSON)],
    )
    .await
    .unwrap();
    }
}

async fn setup() -> Setup {
    let f = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    register_plugins(&f, dir.path()).await;
    Setup {
        f,
        hub_addr: None,
        dir,
        director: DirectorHandle::channel().0,
        stop: CancellationToken::new(),
        engine: None,
        hub_stop: CancellationToken::new(),
        queue_stores: None,
    }
}

impl Setup {
    /// Starts the director (with its own hub). It starts the enabled scenes.
    async fn start_director(&mut self, max_hops: u32) {
        let ctx = self.context(max_hops).await;
        let (handle, commands): (DirectorHandle, mpsc::Receiver<DirectorCommand>) =
            DirectorHandle::channel();
        self.director = handle;
        let engine = Engine::new(ctx, self.f.service);
        self.engine = Some(tokio::spawn(engine.run(commands, self.stop.clone())));
        // Answered once the engine has started the enabled scenes: a scene a
        // test builds afterwards isn't caught half-built by that start.
        tokio::time::timeout(WAIT, self.director.overview())
            .await
            .expect("the director starts")
            .expect("the director answers");
    }

    /// What scenes run in: a hub of their own (running), this test's
    /// folders and queue stores.
    async fn context(&mut self, max_hops: u32) -> Context {
        let hub = Hub::bind(HubConfig::default()).await.unwrap();
        self.hub_addr = Some(hub.local_addr());
        let (running, token) = (hub.clone(), self.hub_stop.clone());
        tokio::spawn(async move { running.run(token).await });
        Context {
            hub,
            budget: Budget::new(64 * 1024 * 1024),
            spill: match &self.queue_stores {
                Some(stores) => {
                    SpillShared::new(stores.clone(), false, 64 * 1024 * 1024, 1024 * 1024 * 1024)
                }
                None => SpillShared::for_tests(
                    self.dir.path().join("spool"),
                    false,
                    64 * 1024 * 1024,
                    1024 * 1024 * 1024,
                    0,
                ),
            },
            max_hops,
            log_level: "info".into(),
            nodes_dir: self.dir.path().join("nodes"),
            files_dir: self.dir.path().join("files"),
            plugin_threads: None,
            preflight_retry: Default::default(),
            tunnels: Default::default(),
            tunnel_logs: super::tunnel_log::TunnelLogs::from_backends(vec![std::sync::Arc::new(
                super::tunnel_log::sqlite::SqliteLogs::new(
                    "sqlite",
                    self.dir
                        .path()
                        .join("spool")
                        .join(super::tunnel_log::TUNNELS_DIR),
                ),
            )]),
        }
    }

    /// Stops the director (and its hub), as a server shutdown does.
    async fn stop_director(&mut self) {
        self.stop.cancel();
        if let Some(engine) = self.engine.take() {
            tokio::time::timeout(WAIT, engine)
                .await
                .expect("the director stops")
                .unwrap();
        }
        self.hub_stop.cancel();
        self.stop = CancellationToken::new();
        self.hub_stop = CancellationToken::new();
    }

    async fn node(&self, scene: &str, plugin: &str) -> String {
        self.f
            .service
            .create_node(scene, node_input(plugin, json!(null)))
            .await
            .unwrap()
            .id
    }

    async fn node_with(&self, scene: &str, plugin: &str, config: serde_json::Value) -> String {
        self.f
            .service
            .create_node(scene, node_input(plugin, config))
            .await
            .unwrap()
            .id
    }

    async fn edge(&self, scene: &str, from: &str, to: &str) {
        self.f
            .service
            .create_edge(scene, edge_input(from, to, json!(null)))
            .await
            .unwrap();
    }

    async fn enabled_scene(&self) -> String {
        let scene = self.f.scene().await.id;
        // Enabling with no nodes is fine; nodes are added before reloading.
        self.f.service.set_enabled(&scene, true).await.unwrap();
        scene
    }

    /// Lines the sinks wrote: `node text hops trace origin attempt hash`.
    fn lines(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(self.dir.path().join("out.txt"))
            .unwrap_or_default()
            .lines()
            .map(|l| l.split(' ').map(str::to_string).collect())
            .collect()
    }

    /// The sink plugin, started by hand (a remote node): run where a node
    /// folder would be, so its output goes to this test's `out.txt`.
    #[cfg(feature = "remote")]
    fn remote_sink(&self) -> tokio::process::Command {
        let cwd = self
            .dir
            .path()
            .join("nodes")
            .join("remote")
            .join("far-sink");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut command = tokio::process::Command::new(plugin_scripts().join("sink.sh"));
        command.current_dir(cwd);
        command
    }

    async fn wait_lines(&self, n: usize) -> Vec<Vec<String>> {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let lines = self.lines();
            if lines.len() >= n {
                return lines;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {n} lines, got {lines:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn status(&self, scene: &str) -> SceneStatus {
        self.director.status(scene).await.unwrap().unwrap()
    }

    /// Each node's pid and launch count: they stay the same while a node
    /// keeps running.
    async fn processes(&self, scene: &str) -> HashMap<String, (Option<u32>, u64)> {
        self.status(scene)
            .await
            .nodes
            .into_iter()
            .map(|n| (n.node_id, (n.status.pid, n.status.launches)))
            .collect()
    }

    /// Waits until `node` has written a line whose text satisfies `test`.
    async fn wait_text(&self, node: &str, test: impl Fn(&str) -> bool) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while !self.lines().iter().any(|l| l[0] == node && test(&l[1])) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {node}; lines: {:?}",
                self.lines()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn count(&self, node: &str) -> usize {
        self.lines().iter().filter(|l| l[0] == node).count()
    }
}

fn texts(lines: &[Vec<String>], node: &str) -> Vec<String> {
    let mut texts: Vec<String> = lines
        .iter()
        .filter(|l| l[0] == node)
        .map(|l| l[1].clone())
        .collect();
    texts.sort();
    texts
}

// --- tests ---

/// A node's queue stats.
async fn queue_of(s: &Setup, scene: &str, node: &str) -> super::queue::QueueStats {
    s.status(scene)
        .await
        .nodes
        .into_iter()
        .find(|n| n.node_id == node)
        .and_then(|n| n.queue)
        .unwrap()
}

#[tokio::test]
async fn rejected_events_are_redelivered_with_a_higher_attempt() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-source").await;
    let sink = s
        .node_with(
            &scene,
            "t-flaky-sink",
            json!({"runtime": {"delivery": {"retry_delay_ms": 20}}}),
        )
        .await;
    s.edge(&scene, &source, &sink).await;
    s.director.reload(&scene).await.unwrap();

    let lines = s.wait_lines(3).await;
    assert_eq!(texts(&lines, &sink), ["a", "b", "c"]);
    // Each was rejected once, then delivered again: same event, attempt 2.
    assert!(lines.iter().all(|l| l[5] == "2"), "{lines:?}");
    let queue = queue_of(&s, &scene, &sink).await;
    assert_eq!(
        (queue.nacked, queue.redelivered, queue.dead_lettered),
        (3, 3, 0)
    );
    assert_eq!((queue.delivered, queue.in_flight), (3, 0));
}

#[tokio::test]
async fn events_that_keep_failing_are_dead_lettered() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-source").await;
    let sink = s
        .node_with(
            &scene,
            "t-failing-sink",
            json!({"runtime": {"delivery": {"retry_delay_ms": 10, "max_attempts": 2}}}),
        )
        .await;
    s.edge(&scene, &source, &sink).await;
    s.director.reload(&scene).await.unwrap();

    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let queue = queue_of(&s, &scene, &sink).await;
        if queue.dead_lettered == 3 {
            // Two attempts each: the first, and one redelivery.
            assert_eq!(
                (queue.nacked, queue.redelivered, queue.delivered),
                (6, 3, 0)
            );
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{queue:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(s.lines().is_empty());
    let report = s.status(&scene).await;
    let sink_report = report.nodes.iter().find(|n| n.node_id == sink).unwrap();
    assert_eq!(
        sink_report.counters.dropped, 3,
        "dead letters count as dropped"
    );
}

#[tokio::test]
async fn events_in_flight_when_a_sink_crashes_are_redelivered() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-source").await;
    let sink = s
        .node_with(
            &scene,
            "t-crash-sink",
            json!({"runtime": {"restart_delay_ms": 50}}),
        )
        .await;
    s.edge(&scene, &source, &sink).await;
    s.director.reload(&scene).await.unwrap();

    // The first launch crashed on its first event without acking it; every
    // event in flight then went to the relaunched plugin.
    let lines = s.wait_lines(3).await;
    assert_eq!(texts(&lines, &sink), ["a", "b", "c"]);
    let first = lines.iter().find(|l| l[1] == "a").unwrap();
    assert_eq!(first[5], "2", "delivered again after the crash: {lines:?}");
    let report = s.status(&scene).await;
    let sink_report = report.nodes.iter().find(|n| n.node_id == sink).unwrap();
    assert_eq!(sink_report.counters.restarts, 1);
    assert_eq!(sink_report.counters.dropped, 0);
}

#[tokio::test]
async fn source_transform_sink_pipeline_with_metadata_status_and_stop() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-source").await;
    let upper = s.node(&scene, "t-upper").await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &upper).await;
    s.edge(&scene, &upper, &sink).await;
    s.director.reload(&scene).await.unwrap();

    let lines = s.wait_lines(3).await;
    assert_eq!(texts(&lines, &sink), ["A", "B", "C"]);
    for line in &lines {
        assert_eq!(
            line[2], "2",
            "source → transform → sink is two hops: {line:?}"
        );
        assert_eq!(line[4], source, "origin is the source node");
        assert_eq!(line[3].len(), 26, "trace id is a ULID");
    }
    let mut traces: Vec<&String> = lines.iter().map(|l| &l[3]).collect();
    traces.dedup();
    assert_eq!(traces.len(), 3, "one trace per source event");

    let status = s.status(&scene).await;
    assert_eq!(status.state, SceneState::Running);
    assert_eq!(
        status.max_hops,
        Some(32),
        "no scene limit: the server default"
    );
    assert_eq!(status.nodes.len(), 3);
    let sink_report = status.nodes.iter().find(|n| n.node_id == sink).unwrap();
    assert_eq!(sink_report.queue.as_ref().unwrap().delivered, 3);
    // Counters: what each node produced and received.
    let counters = |id: &str| {
        status
            .nodes
            .iter()
            .find(|n| n.node_id == id)
            .unwrap()
            .counters
            .clone()
    };
    let (s_c, u_c, k_c) = (counters(&source), counters(&upper), counters(&sink));
    assert_eq!((s_c.emitted, s_c.received), (3, 0), "source");
    assert_eq!((u_c.emitted, u_c.received), (3, 3), "transform");
    assert_eq!((k_c.emitted, k_c.received), (0, 3), "sink");
    for c in [&s_c, &u_c, &k_c] {
        assert_eq!((c.dropped, c.mapping_errors, c.restarts), (0, 0, 0));
    }
    // Bytes: what one produced, the next was handed (no mappings on the way).
    assert!(s_c.emitted_bytes > 0, "{s_c:?}");
    assert_eq!(
        u_c.received_bytes, s_c.emitted_bytes,
        "transform got the source's bytes"
    );
    assert!(u_c.emitted_bytes > 0, "{u_c:?}");
    assert_eq!(
        k_c.received_bytes, u_c.emitted_bytes,
        "sink got the transform's bytes"
    );
    assert_eq!((s_c.received_bytes, k_c.emitted_bytes), (0, 0));
    // The server overview lists the scene.
    let overview = s.director.overview().await.unwrap();
    let summary = overview
        .scenes
        .iter()
        .find(|x| x.scene_id == scene)
        .unwrap();
    assert_eq!(summary.state, SceneState::Running);
    assert_eq!((summary.nodes, summary.running_nodes), (3, 3));
    assert_eq!(
        (summary.emitted_bytes, summary.received_bytes),
        (
            s_c.emitted_bytes + u_c.emitted_bytes,
            u_c.received_bytes + k_c.received_bytes
        )
    );
    assert_eq!(overview.queued_memory.limit_bytes, 64 * 1024 * 1024);
    assert!(overview.hub_address.starts_with("127.0.0.1:"));

    s.director.request_stop(&scene);
    let status = s.status(&scene).await;
    assert_eq!(status.state, SceneState::Stopped);
    assert!(status.nodes.is_empty());
}

#[tokio::test]
async fn fan_out_and_fan_in() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let first = s.node(&scene, "t-source").await;
    let second = s.node(&scene, "t-source").await;
    let both = s.node(&scene, "t-sink").await;
    let only_first = s.node(&scene, "t-sink").await;
    s.edge(&scene, &first, &both).await;
    s.edge(&scene, &second, &both).await;
    s.edge(&scene, &first, &only_first).await;
    s.director.reload(&scene).await.unwrap();

    let lines = s.wait_lines(9).await;
    assert_eq!(texts(&lines, &both), ["a", "a", "b", "b", "c", "c"]);
    assert_eq!(texts(&lines, &only_first), ["a", "b", "c"]);
}

#[tokio::test]
async fn a_failed_node_that_isnt_critical_doesnt_hold_up_the_others() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-ticker").await;
    let healthy = s.node(&scene, "t-sink").await;
    // Never starts in time, and a full queue would block its producer.
    let failing = s
        .node_with(
            &scene,
            "t-sink",
            json!({"runtime": {
                "init_timeout_ms": 1,
                "max_restarts": 0,
                "queue": {"capacity": 1, "when_full": "block", "block_timeout_ms": 60000},
            }}),
        )
        .await;
    s.edge(&scene, &source, &failing).await;
    s.edge(&scene, &source, &healthy).await;
    s.director.reload(&scene).await.unwrap();

    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = s.director.status(&scene).await.unwrap().unwrap();
        if status.nodes.iter().any(|n| {
            n.node_id == failing && n.status.state == crate::modules::supervisor::NodeState::Failed
        }) {
            assert_eq!(status.state, SceneState::Running, "{status:?}");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{status:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let before = s.lines().len();
    s.wait_lines(before + 10).await;
}

#[tokio::test]
async fn a_cycle_is_stopped_by_the_scenes_hop_limit() {
    let mut s = setup().await;
    s.start_director(32).await; // server default
    // Enabled once it's whole: the source emits as soon as it runs.
    let scene = s.f.scene().await.id;
    let limit = crate::modules::scene::service::SceneInput {
        name: "scene".into(),
        max_hops: Some(6), // the scene's own limit wins
        ..Default::default()
    };
    s.f.service.update_scene(&scene, &limit).await.unwrap();
    let source = s.node(&scene, "t-source").await;
    let t1 = s.node(&scene, "t-pass").await;
    let t2 = s.node(&scene, "t-pass").await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &t1).await;
    s.edge(&scene, &t1, &t2).await;
    s.edge(&scene, &t2, &t1).await;
    s.edge(&scene, &t2, &sink).await;
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();

    // Each event reaches the sink at hop 3 (s→t1→t2→sink) and 5 (one more
    // lap); the next lap would be hop 7 > 6.
    let lines = s.wait_lines(6).await;
    let mut hops: Vec<&str> = lines.iter().map(|l| l[2].as_str()).collect();
    hops.sort();
    assert_eq!(hops, ["3", "3", "3", "5", "5", "5"]);
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = s.status(&scene).await;
        assert_eq!(status.max_hops, Some(6));
        let t2_report = status.nodes.iter().find(|n| n.node_id == t2).unwrap();
        if t2_report.dropped_hops == 3 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{status:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(s.lines().len(), 6, "nothing more gets through");
}

#[tokio::test]
async fn a_reload_keeps_unchanged_nodes_and_swaps_edges_mappings_and_hop_limit() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let ticker = s.node(&scene, "t-ticker").await;
    let a = s.node(&scene, "t-sink").await;
    let to_a =
        s.f.service
            .create_edge(&scene, edge_input(&ticker, &a, json!(null)))
            .await
            .unwrap()
            .id;
    s.director.reload(&scene).await.unwrap();
    s.wait_text(&a, |t| t == "t3").await;
    let before = s.processes(&scene).await;
    assert!(
        before
            .values()
            .all(|(pid, launches)| pid.is_some() && *launches == 1)
    );

    // A new sink behind a mapping: only it starts.
    let b = s.node(&scene, "t-sink").await;
    let to_b =
        s.f.service
            .create_edge(
                &scene,
                edge_input(
                    &ticker,
                    &b,
                    json!({"rules": [{"target": "text", "value": "mapped"}]}),
                ),
            )
            .await
            .unwrap()
            .id;
    s.director.reload(&scene).await.unwrap();
    s.wait_text(&b, |t| t == "mapped").await;
    let after = s.processes(&scene).await;
    assert_eq!(after[&ticker], before[&ticker], "the source kept running");
    assert_eq!(after[&a], before[&a], "the first sink kept running");
    let a_before = s.count(&a);
    s.wait_text(&a, |t| t == format!("t{}", a_before + 5)).await;

    // Edges and mappings change without any restart.
    s.f.service.delete_edge(&scene, &to_a).await.unwrap();
    s.f.service
        .update_edge(
            &scene,
            &to_b,
            edge_input(
                &ticker,
                &b,
                json!({"rules": [{"target": "text", "value": "changed"}]}),
            ),
        )
        .await
        .unwrap();
    s.director.reload(&scene).await.unwrap();
    s.wait_text(&b, |t| t == "changed").await;
    assert_eq!(s.processes(&scene).await, after, "nothing restarted");
    tokio::time::sleep(Duration::from_millis(200)).await; // events in flight
    let a_count = s.count(&a);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(s.count(&a), a_count, "the first sink gets nothing any more");

    // So does the hop limit.
    let limit = crate::modules::scene::service::SceneInput {
        name: "scene".into(),
        max_hops: Some(7),
        ..Default::default()
    };
    s.f.service.update_scene(&scene, &limit).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    let status = s.status(&scene).await;
    assert_eq!(status.max_hops, Some(7));
    assert_eq!(s.processes(&scene).await, after, "nothing restarted");
    // The kept nodes' counters carry on.
    let source = status.nodes.iter().find(|n| n.node_id == ticker).unwrap();
    assert!(source.counters.emitted as usize > a_count, "{source:?}");

    // A flow limit changes: the plugin reconnects with it, no restart.
    let accepted = |status: &SceneStatus| {
        status
            .nodes
            .iter()
            .find(|n| n.node_id == ticker)
            .map_or(0, |n| n.link.connections.accepted)
    };
    let before_flow = accepted(&s.status(&scene).await);
    s.f.service
        .update_node(
            &scene,
            &ticker,
            node_input("t-ticker", json!({"runtime": {"credit_window": 2}})),
        )
        .await
        .unwrap();
    s.director.reload(&scene).await.unwrap();
    let deadline = tokio::time::Instant::now() + WAIT;
    while accepted(&s.status(&scene).await) <= before_flow {
        assert!(tokio::time::Instant::now() < deadline, "no reconnect");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(s.processes(&scene).await, after, "nothing restarted");
    // Events still flow.
    let b_count = s.count(&b);
    while s.count(&b) < b_count + 3 {
        assert!(tokio::time::Instant::now() < deadline, "no more events");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // A removed node stops; the rest keep running.
    s.f.service.delete_node(&scene, &a).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    let now = s.processes(&scene).await;
    assert_eq!(now.len(), 2);
    assert_eq!(now[&ticker], after[&ticker]);
    assert_eq!(now[&b], after[&b]);
}

#[tokio::test]
async fn a_changed_node_restarts_alone() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let ticker = s.node(&scene, "t-ticker").await;
    let transform = s.node(&scene, "t-pass").await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &ticker, &transform).await;
    s.edge(&scene, &transform, &sink).await;
    s.director.reload(&scene).await.unwrap();
    s.wait_text(&sink, |t| t.starts_with('t')).await;
    let before = s.processes(&scene).await;

    // Another plugin for the transform: only it restarts.
    s.f.service
        .update_node(&scene, &transform, node_input("t-upper", json!(null)))
        .await
        .unwrap();
    s.director.reload(&scene).await.unwrap();
    s.wait_text(&sink, |t| t.starts_with('T')).await;
    let after = s.processes(&scene).await;
    assert_eq!(after[&ticker], before[&ticker]);
    assert_eq!(after[&sink], before[&sink]);
    assert_ne!(after[&transform].0, before[&transform].0, "a new process");

    // A config change counts as a change too.
    s.f.service
        .update_node(
            &scene,
            &transform,
            node_input("t-upper", json!({"runtime": {"init_timeout_ms": 20000}})),
        )
        .await
        .unwrap();
    s.director.reload(&scene).await.unwrap();
    let again = s.processes(&scene).await;
    assert_ne!(again[&transform].0, after[&transform].0);
    assert_eq!(again[&ticker], before[&ticker]);
}

#[cfg(feature = "remote")] // creates remote nodes
#[tokio::test]
async fn a_changed_remote_node_keeps_its_plugin_connected() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let ticker = s.node(&scene, "t-ticker").await;
    let token = "remote-sink-shared-token";
    let config = |capacity: u64| {
        json!({"launch": "remote", "remote_id": "far-sink", "token": token,
               "runtime": {"queue": {"capacity": capacity}}})
    };
    let remote =
        s.f.service
            .create_node(&scene, node_input("t-sink", config(100)))
            .await
            .unwrap()
            .id;
    s.edge(&scene, &ticker, &remote).await;
    s.director.reload(&scene).await.unwrap();
    let addr = s.hub_addr.unwrap();
    let mut plugin = s
        .remote_sink()
        .args([
            "--id",
            "far-sink",
            "--host",
            &addr.ip().to_string(),
            "--port",
            &addr.port().to_string(),
        ])
        .env("FLWRS_TOKEN", token)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    s.wait_text("far-sink", |t| t == "t3").await;

    // The node changes (its queue): the hub drops the connection without a
    // Shutdown, and the plugin reconnects to the new node.
    s.f.service
        .update_node(&scene, &remote, node_input("t-sink", config(200)))
        .await
        .unwrap();
    s.director.reload(&scene).await.unwrap();
    let count = s.count("far-sink");
    s.wait_text("far-sink", |t| {
        t.strip_prefix('t')
            .and_then(|n| n.parse::<usize>().ok())
            .is_some_and(|n| n > count + 3)
    })
    .await;
    assert!(
        plugin.try_wait().unwrap().is_none(),
        "the remote plugin kept running"
    );
    let status = s.status(&scene).await;
    let node = status.nodes.iter().find(|n| n.node_id == remote).unwrap();
    assert_eq!(
        node.status.state,
        crate::modules::supervisor::NodeState::Running
    );
}

/// A consumer's byte window: with one byte, the hub sends an event only
/// while nothing else is unacked (one event may go past the window).
#[cfg(feature = "remote")] // creates remote nodes
#[tokio::test]
async fn a_consumers_byte_window_holds_back_what_it_sends() {
    use flwrs_plugin::plugin::frame::{PROTOCOL_VERSION, read_frame, write_message};
    use flwrs_plugin::schema::protocol::{
        Ack, Initialize, InitializeResponse, capability::Enum as Capability,
        msg_code::Enum as MsgCode, plugin_type::Enum as PbPluginType,
    };
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-source").await;
    let token = "byte-window-token";
    let remote =
        s.f.service
            .create_node(
                &scene,
                node_input(
                    "t-sink",
                    json!({"launch": "remote", "remote_id": "far-sink", "token": token}),
                ),
            )
            .await
            .unwrap()
            .id;
    s.edge(&scene, &source, &remote).await;
    s.director.reload(&scene).await.unwrap();

    let mut conn = tokio::net::TcpStream::connect(s.hub_addr.unwrap())
        .await
        .unwrap();
    let init = Initialize {
        instance_id: "far-sink".into(),
        plugin_version: "1.0.0".into(),
        plugin_type: PbPluginType::Sink as i32,
        token: token.into(),
        in_schema: Some(text_schema().into()),
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        capabilities: vec![Capability::Acks as i32],
        max_unacked: 10,
        max_unacked_bytes: 1,
        ..Default::default()
    };
    write_message(&mut conn, &init).await.unwrap();
    let next = async |conn: &mut tokio::net::TcpStream, wait: Duration| loop {
        match tokio::time::timeout(wait, read_frame(conn)).await {
            Err(_) => return None,
            Ok(frame) => {
                let frame = frame.unwrap().expect("the hub closed the connection");
                if !matches!(frame.code(), MsgCode::Ping | MsgCode::Credit) {
                    return Some(frame);
                }
            }
        }
    };
    let response: InitializeResponse = next(&mut conn, WAIT)
        .await
        .expect("InitializeResponse")
        .decode()
        .unwrap();
    assert_eq!(response.max_unacked_bytes, 1);
    let mut texts = vec![];
    for _ in 0..3 {
        let frame = next(&mut conn, WAIT).await.expect("an event");
        assert_eq!(frame.code(), MsgCode::Event);
        let event: flwrs_plugin::schema::protocol::Event = frame.decode().unwrap();
        texts.push(text_of(&event.payload.unwrap()));
        // Nothing more while this one is unacked.
        assert!(
            next(&mut conn, Duration::from_millis(200)).await.is_none(),
            "a second event sent within the byte window"
        );
        write_message(
            &mut conn,
            &Ack {
                up_to: frame.header.seq,
                seqs: vec![],
            },
        )
        .await
        .unwrap();
    }
    assert_eq!(texts, ["a", "b", "c"]);
}

#[tokio::test]
async fn a_scene_that_fails_its_checks_doesnt_start() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-source").await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &sink).await;
    // Break the graph behind the scene service's back: a sink → source edge.
    let db = s.f.plugins.service.db().raw();
    db.execute(
        "INSERT INTO scene_edges (id, scene_id, source_node_id, target_node_id) VALUES ('bad', ?1, ?2, ?3)",
        flwrs_core::sqlite::args![&scene, &sink, &source],
    )
    .await
    .unwrap();

    let err = s.director.reload(&scene).await.unwrap_err();
    assert!(
        err.to_string().contains("a sink can't send events"),
        "{err}"
    );
    let status = s.status(&scene).await;
    assert_eq!(status.state, SceneState::Failed);
    assert_eq!(
        status.errors,
        [
            "edge bad: a sink can't send events",
            "edge bad: a source can't receive events"
        ]
    );
    assert!(status.nodes.is_empty(), "nothing was started");
}

#[tokio::test]
async fn a_durable_scene_keeps_its_events_across_a_restart() {
    let mut s = setup().await;
    durable_restart(&mut s).await;
}

/// The same, with the queues in a Postgres store (`FLWRS_TEST_POSTGRES`),
/// in each table layout.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_durable_scene_keeps_its_events_across_a_restart_in_postgres() {
    use crate::modules::director::config::QueueTables;
    let Some(store) = flwrs_core::postgres::test_store() else {
        return;
    };
    for tables in [QueueTables::PerQueue, QueueTables::Shared] {
        let mut s = setup().await;
        let text = format!(
            "[pg]\nbackend = \"postgres\"\nurl = \"{}\"\ntls = \"disable\"",
            store.url
        );
        let stores =
            flwrs_core::store::Stores::parse(&text.parse::<toml::Table>().unwrap()).unwrap();
        let (schema, _drop) = flwrs_core::postgres::test_schema(&store);
        s.queue_stores = Some(
            super::queue::QueueStores::new(
                &stores,
                &super::queue::store::QueueStoreSettings {
                    picks: crate::modules::director::queue::picks::StorePicks {
                        any: Some("pg".into()),
                        ..Default::default()
                    },
                    spool_dir: "spool".into(),
                    min_free_bytes: 0,
                    postgres_schema: schema,
                    postgres_tables: tables,
                    ledger: crate::modules::director::queue::ledger::Ledger::of_server(),
                },
            )
            .unwrap(),
        );
        durable_restart(&mut s).await;
        assert_eq!(
            files_under(&s.dir.path().join("spool")),
            0,
            "{tables:?}: nothing in files"
        );
        s.stop_director().await;
    }
}

/// The same, with the queues in a MySQL / MariaDB store
/// (`FLWRS_TEST_MYSQL`, `FLWRS_TEST_MARIADB`), in each table layout.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_durable_scene_keeps_its_events_across_a_restart_in_mysql() {
    use crate::modules::director::config::QueueTables;
    for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
        let Some(store) = flwrs_core::mysql::test_store_from(var) else {
            continue;
        };
        for tables in [QueueTables::PerQueue, QueueTables::Shared] {
            let mut s = setup().await;
            let text = format!(
                "[my]\nbackend = \"mysql\"\nurl = \"{}\"\ntls = \"disable\"",
                store.url
            );
            let stores =
                flwrs_core::store::Stores::parse(&text.parse::<toml::Table>().unwrap()).unwrap();
            let (database, _drop) = flwrs_core::mysql::test_database(&store);
            s.queue_stores = Some(
                super::queue::QueueStores::new(
                    &stores,
                    &super::queue::store::QueueStoreSettings {
                        picks: crate::modules::director::queue::picks::StorePicks {
                            any: Some("my".into()),
                            ..Default::default()
                        },
                        spool_dir: "spool".into(),
                        min_free_bytes: 0,
                        postgres_schema: database,
                        postgres_tables: tables,
                        ledger: crate::modules::director::queue::ledger::Ledger::of_server(),
                    },
                )
                .unwrap(),
            );
            durable_restart(&mut s).await;
            assert_eq!(
                files_under(&s.dir.path().join("spool")),
                0,
                "{var} {tables:?}: nothing in files"
            );
            s.stop_director().await;
        }
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
fn files_under(dir: &std::path::Path) -> usize {
    walk(dir).len()
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

async fn durable_restart(s: &mut Setup) {
    s.start_director(32).await;
    let scene = s.f.scene().await.id;
    let input = crate::modules::scene::service::SceneInput {
        name: "durable".into(),
        defaults: crate::modules::node_config::SceneDefaults {
            durable: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    s.f.service.update_scene(&scene, &input).await.unwrap();
    let source = s.node(&scene, "t-source").await;
    let sink = s
        .node_with(
            &scene,
            "t-gated-sink",
            json!({"runtime": {"delivery": {"retry_delay_ms": 20, "max_attempts": 1000}}}),
        )
        .await;
    s.edge(&scene, &source, &sink).await;
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();

    // The sink keeps rejecting: the three events wait in its durable queue.
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let queue = queue_of(s, &scene, &sink).await;
        if queue.durable && queue.disk_len == 3 && queue.nacked >= 3 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{queue:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    s.stop_director().await;
    assert!(s.lines().is_empty());

    // The server starts again, and the sink now accepts: the kept events
    // are delivered (marked as possible duplicates), besides the source's
    // new run.
    std::fs::write(s.dir.path().join("out.open"), "").unwrap();
    s.start_director(32).await;
    let lines = s.wait_lines(6).await;
    assert_eq!(texts(&lines, &sink), ["a", "a", "b", "b", "c", "c"]);
    let replayed = lines.iter().filter(|l| l[5] != "1").count();
    assert!(replayed >= 3, "{lines:?}");
}

#[tokio::test]
async fn a_purge_drops_what_a_stopped_durable_scene_kept() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.f.scene().await.id;
    let input = crate::modules::scene::service::SceneInput {
        name: "durable".into(),
        defaults: crate::modules::node_config::SceneDefaults {
            durable: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    s.f.service.update_scene(&scene, &input).await.unwrap();
    let source = s.node(&scene, "t-source").await;
    // Rejecting all along, however slow the machine: never dead-lettered.
    let sink = s
        .node_with(
            &scene,
            "t-gated-sink",
            json!({"runtime": {"delivery": {"max_attempts": 1000}}}),
        )
        .await;
    s.edge(&scene, &source, &sink).await;
    s.f.service.set_enabled(&scene, true).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    let deadline = tokio::time::Instant::now() + WAIT;
    // Written, not only waiting to be (`disk_len` counts those too): a queue
    // closed before it could write them doesn't keep them.
    while queue_of(&s, &scene, &sink).await.spilled < 3 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Disabled: the scene stops, its durable queue's file stays.
    s.f.service.set_enabled(&scene, false).await.unwrap();
    s.director.reload(&scene).await.unwrap();
    let spool = s.dir.path().join("spool").join(&scene);
    assert!(std::fs::read_dir(&spool).unwrap().count() > 0);
    assert_eq!(s.director.purge(&scene, Some(&sink)).await.unwrap(), 3);
    assert_eq!(s.director.purge(&scene, None).await.unwrap(), 0);
}

#[tokio::test]
async fn enabled_scenes_start_with_the_director_and_stop_with_it() {
    let mut s = setup().await;
    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-source").await;
    let sink = s.node(&scene, "t-sink").await;
    s.edge(&scene, &source, &sink).await;
    let disabled = s.f.scene().await.id;
    s.node(&disabled, "t-source").await;

    s.start_director(32).await;
    let lines = s.wait_lines(3).await;
    assert_eq!(texts(&lines, &sink), ["a", "b", "c"]);
    assert!(s.director.status(&disabled).await.unwrap().is_none());

    s.stop.cancel();
    tokio::time::timeout(WAIT, s.engine.take().unwrap())
        .await
        .expect("the director stops")
        .unwrap();
}

#[cfg(feature = "remote")] // creates remote nodes
#[tokio::test]
async fn a_remote_node_is_reached_by_its_remote_id() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-source").await;
    let token = "remote-sink-shared-token";
    let remote =
        s.f.service
            .create_node(
                &scene,
                node_input(
                    "t-sink",
                    json!({"launch": "remote", "remote_id": "far-sink", "token": token}),
                ),
            )
            .await
            .unwrap()
            .id;
    s.edge(&scene, &source, &remote).await;
    s.director.reload(&scene).await.unwrap();

    // The operator starts the remote plugin with its remote_id, not the node id.
    let addr = s.hub_addr.unwrap();
    let mut plugin = s
        .remote_sink()
        .args([
            "--id",
            "far-sink",
            "--host",
            &addr.ip().to_string(),
            "--port",
            &addr.port().to_string(),
        ])
        .env("FLWRS_TOKEN", token)
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let lines = s.wait_lines(3).await;
    assert_eq!(texts(&lines, "far-sink"), ["a", "b", "c"]);
    s.director.request_stop(&scene);
    let status = s.status(&scene).await;
    assert_eq!(status.state, SceneState::Stopped);
    // The remote plugin got Shutdown and exits by itself.
    let exit = tokio::time::timeout(WAIT, plugin.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(exit.success());
}

#[tokio::test]
async fn spill_enabled_queues_deliver_in_order_and_spool_files_are_cleaned_up() {
    let mut s = setup().await;
    // A leftover from an "earlier run" is removed when the director starts.
    let spool = s.dir.path().join("spool");
    std::fs::create_dir_all(spool.join("old-scene")).unwrap();
    std::fs::write(spool.join("old-scene/node.db"), b"stale").unwrap();
    s.start_director(32).await;
    let deadline = tokio::time::Instant::now() + WAIT;
    while spool.join("old-scene").exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "leftover not removed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-source").await;
    // The sink connects only once the test opens its gate: until then the
    // source's three events queue up, one in memory and two on disk.
    let sink = s
        .f
        .service
        .create_node(
            &scene,
            node_input(
                "t-late-sink",
                json!({"runtime": {
                    "init_timeout_ms": 20000,
                    "queue": {"spill": {"enabled": true, "memory_max_events": 1, "write_batch": 1}},
                }}),
            ),
        )
        .await
        .unwrap()
        .id;
    s.edge(&scene, &source, &sink).await;
    s.director.reload(&scene).await.unwrap();

    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let queue = queue_of(&s, &scene, &sink).await;
        if queue.len == 1 && queue.spilled == 2 && queue.disk_len == 2 {
            assert!(queue.spill && queue.spilling, "{queue:?}");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{queue:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    std::fs::write(s.dir.path().join("out.open"), "").unwrap();

    let lines = s.wait_lines(3).await;
    let order: Vec<&str> = lines.iter().map(|l| l[1].as_str()).collect();
    assert_eq!(order, ["a", "b", "c"], "delivered in order");
    // Back from disk, and drained, once the last delivery is acknowledged.
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let queue = queue_of(&s, &scene, &sink).await;
        if queue.delivered == 3 && !queue.spilling && queue.disk_len == 0 {
            assert_eq!(queue.refilled, 2, "{queue:?}");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{queue:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    s.director.request_stop(&scene);
    assert_eq!(s.status(&scene).await.state, SceneState::Stopped);
    assert!(
        !spool.join(&scene).exists(),
        "the scene's spool folder is removed"
    );
}

#[tokio::test]
async fn mappings_are_applied_and_survive_export_and_import() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-source").await;
    let upper = s.node(&scene, "t-upper").await;
    let sink = s.node(&scene, "t-sink").await;
    // source → upper copies the field under its own name (a no-op copy);
    // upper → sink replaces the payload with a constant built from rules.
    s.f.service
        .create_edge(
            &scene,
            edge_input(
                &source,
                &upper,
                json!({"rules": [{"target": "text", "source": "text"}]}),
            ),
        )
        .await
        .unwrap();
    s.f.service
        .create_edge(
            &scene,
            edge_input(
                &upper,
                &sink,
                json!({"mode": "replace", "rules": [{"target": "text", "value": "mapped"}]}),
            ),
        )
        .await
        .unwrap();
    s.director.reload(&scene).await.unwrap();
    let lines = s.wait_lines(3).await;
    assert_eq!(texts(&lines, &sink), ["mapped", "mapped", "mapped"]);
    let status = s.status(&scene).await;
    assert!(
        status.nodes.iter().all(|n| n.mapping_errors == 0),
        "{status:?}"
    );

    // Move the scene: export, import as a new scene, run that one.
    let export = s.f.service.export_scene(&scene, false).await.unwrap();
    s.f.service.set_enabled(&scene, false).await.unwrap();
    s.director.request_stop(&scene);
    let imported = s.f.service.import_scene(&export.bytes).await.unwrap();
    assert!(imported.check.problems.is_empty(), "{:?}", imported.check);
    let copy = imported.scene.id;
    s.f.service.set_enabled(&copy, true).await.unwrap();
    s.director.reload(&copy).await.unwrap();
    let copied_sink =
        s.f.service
            .list_nodes(&copy)
            .await
            .unwrap()
            .into_iter()
            .find(|n| n.plugin_id == "t-sink")
            .unwrap()
            .id;
    let lines = s.wait_lines(6).await;
    assert_eq!(texts(&lines, &copied_sink), ["mapped", "mapped", "mapped"]);
}

#[cfg(feature = "mapping-lua")]
#[tokio::test]
async fn lua_filters_and_scripts_run_and_survive_export_and_import() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-source").await;
    let sink = s.node(&scene, "t-sink").await;
    s.f.service
        .create_edge(
            &scene,
            edge_input(
                &source,
                &sink,
                json!({
                    "filter": {"lua": "return payload.text ~= 'b'"},
                    "script": {"lua": "return { text = payload.text:upper() .. meta.hops }"}
                }),
            ),
        )
        .await
        .unwrap();
    s.director.reload(&scene).await.unwrap();
    // "b" is filtered out; the others are reshaped (hop 1: source → sink).
    let lines = s.wait_lines(2).await;
    assert_eq!(texts(&lines, &sink), ["A1", "C1"]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(s.lines().len(), 2, "nothing for the filtered event");

    let export = s.f.service.export_scene(&scene, false).await.unwrap();
    s.f.service.set_enabled(&scene, false).await.unwrap();
    s.director.request_stop(&scene);
    let imported = s.f.service.import_scene(&export.bytes).await.unwrap();
    assert!(imported.check.problems.is_empty(), "{:?}", imported.check);
    let copy = imported.scene.id;
    s.f.service.set_enabled(&copy, true).await.unwrap();
    s.director.reload(&copy).await.unwrap();
    let copied_sink =
        s.f.service
            .list_nodes(&copy)
            .await
            .unwrap()
            .into_iter()
            .find(|n| n.plugin_id == "t-sink")
            .unwrap()
            .id;
    let lines = s.wait_lines(4).await;
    assert_eq!(texts(&lines, &copied_sink), ["A1", "C1"]);
}

/// Without Lua support, a scene with a Lua mapping can exist (e.g. imported)
/// but doesn't start: it's a launch blocker.
#[cfg(not(feature = "mapping-lua"))]
#[tokio::test]
async fn without_lua_a_scene_with_lua_doesnt_start() {
    let mut s = setup().await;
    s.start_director(32).await;
    let scene = s.enabled_scene().await;
    let source = s.node(&scene, "t-source").await;
    let sink = s.node(&scene, "t-sink").await;
    // The scene service refuses Lua in this build; put it there like an import would.
    let db = s.f.plugins.service.db().raw();
    db.execute(
        "INSERT INTO scene_edges (id, scene_id, source_node_id, target_node_id, mapping) VALUES ('lua', ?1, ?2, ?3, ?4)",
        flwrs_core::sqlite::args![&scene, &source, &sink, r#"{"script": {"lua": "return payload"}}"#],
    )
    .await
    .unwrap();
    let err = s.director.reload(&scene).await.unwrap_err();
    assert!(
        err.to_string().contains("built without Lua support"),
        "{err}"
    );
    let status = s.status(&scene).await;
    assert_eq!(status.state, SceneState::Failed);
    assert!(status.nodes.is_empty(), "nothing started");
}
