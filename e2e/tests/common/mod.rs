//! What the end-to-end tests share: building the server, starting it (one
//! or several instances, each in its own folder), waiting for it, and REST
//! calls. Each test file uses part of it.
#![allow(dead_code, reason = "each test file uses part of the helpers")]

pub mod cluster;

use serde_json::Value;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// How long a server gets to start (or to give up).
pub const START_TIMEOUT: Duration = Duration::from_secs(60);

pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// Where test servers' ports come from: below what Linux (32768 up), macOS
/// and Windows (49152 up) give to outgoing connections. A port of theirs,
/// free when picked, may be a database connection's by the time the server
/// binds it.
const PORTS: std::ops::Range<u16> = 20_000..32_000;

/// The ports this process picked: a locked file each, so no other test
/// process picks one before its server listens. The locks end with the
/// process.
static PICKED: parking_lot::Mutex<Vec<std::fs::File>> = parking_lot::Mutex::new(Vec::new());

/// A port nothing listens on at 127.0.0.1, this caller's alone. A port may
/// be free there and still one a service listens on for another address (a
/// container's forwarded port on `[::]` or `0.0.0.0`): binding it would take
/// that service's local connections, so a port something answers on is
/// skipped.
pub fn free_port() -> u16 {
    use std::hash::{BuildHasher, Hasher};
    let dir = std::env::temp_dir().join("flwrs-e2e-ports");
    std::fs::create_dir_all(&dir).unwrap();
    let start = std::hash::RandomState::new().build_hasher().finish();
    let count = PORTS.len() as u64;
    for i in 0..count {
        let port = PORTS.start + ((start % count + i) % count) as u16;
        let lock = std::fs::File::create(dir.join(port.to_string())).unwrap();
        if lock.try_lock().is_err() {
            continue;
        }
        let taken = std::net::TcpListener::bind(("127.0.0.1", port)).is_err()
            || TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                Duration::from_millis(200),
            )
            .is_ok();
        if !taken {
            PICKED.lock().push(lock);
            return port;
        }
    }
    panic!("no free port in {PORTS:?}");
}

pub fn wait_for_port(port: u16, what: &str) {
    let deadline = Instant::now() + START_TIMEOUT;
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "{what} didn't listen on {port}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Where this test builds `what` (the server, a package):
/// `<target>/e2e/<what>`.
///
/// Not the outer run's target folder, and not one shared folder either: a
/// workspace crate's build artifacts don't depend on its features, and a
/// single-package build enables fewer of them (the server's `flwrs-plugin`
/// has `package`, a plugin's has `cli`). Sharing a folder, each build would
/// rebuild `flwrs-plugin` and everything on it for its own features, the
/// next `cargo test` would rebuild them back, and the outer run's doctests
/// lost the artifacts they were using ("can't find crate"). One folder per
/// build stays warm between runs, and lets the builds run in parallel.
pub fn target_dir(what: &str) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root().join("target"))
        .join("e2e")
        .join(what)
}

/// How many of these tests run at once when `NEXTEST_PROFILE` doesn't say
/// (as `.config/nextest.toml`'s default).
const AT_ONCE: usize = 5;

static TURNS: std::sync::LazyLock<tokio::sync::Semaphore> = std::sync::LazyLock::new(|| {
    let at_once = std::env::var("NEXTEST_PROFILE")
        .ok()
        .and_then(|p| p.strip_prefix("e2e-")?.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(AT_ONCE);
    tokio::sync::Semaphore::new(at_once)
});

/// Taken by every test for its whole run, first thing: `cargo test` runs a
/// binary's tests as threads of one process, and too many of these at once
/// overload the machine. `NEXTEST_PROFILE=e2e-<n>` says how many, as for
/// nextest (which runs each in a process of its own and keeps count itself:
/// `.config/nextest.toml`).
pub async fn turn() -> tokio::sync::SemaphorePermit<'static> {
    TURNS.acquire().await.expect("never closed")
}

/// [`turn`], for a test without a runtime.
pub fn turn_blocking() -> tokio::sync::SemaphorePermit<'static> {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(turn())
}

/// The server binary, built like the rest of this test run (debug), with
/// the default features (`full`: cluster mode included).
pub fn server_binary() -> PathBuf {
    if let Some(built) = built() {
        return built.join(format!("flwrs-app{}", std::env::consts::EXE_SUFFIX));
    }
    build_server(&target_dir("flwrs-app"))
}

/// Everything the tests run, built ahead of them into one folder (CI builds
/// once for several machines): `FLWRS_E2E_BUILT` names it, `builds.rs` fills
/// it. It holds the server and, per plugin, `<plugin>/` with its package and
/// its program. Unset: each test builds what it needs.
pub fn built() -> Option<PathBuf> {
    std::env::var_os("FLWRS_E2E_BUILT").map(PathBuf::from)
}

/// The plugin's program on its own, for tests that start it themselves
/// (after [`package`] built it).
pub fn plugin_program(plugin: &str) -> PathBuf {
    let name = program_name(plugin);
    match built() {
        Some(built) => built.join(plugin).join(name),
        None => target_dir(plugin).join("debug").join(name),
    }
}

pub fn program_name(plugin: &str) -> String {
    let name = plugin.replace('_', "-");
    format!("flwrs-{name}{}", std::env::consts::EXE_SUFFIX)
}

/// Builds the server in the target folder `target`.
pub fn build_server(target: &Path) -> PathBuf {
    let status = Command::new(env!("CARGO"))
        .args(["build", "-q", "-p", "flwrs-app"])
        .env("CARGO_TARGET_DIR", target)
        .current_dir(root())
        .status()
        .unwrap();
    assert!(status.success(), "building flwrs-app");
    target
        .join("debug")
        .join(format!("flwrs-app{}", std::env::consts::EXE_SUFFIX))
}

/// A running server, stopped when dropped.
pub struct Server {
    pub child: Child,
    /// `http://127.0.0.1:<port>/api`.
    pub base: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The sections every test config starts with: the management API on
/// `port`, logs to the console, plugins in `plugins/`, the hub on a free port.
pub fn base_config(port: u16) -> String {
    format!(
        r#"
[http]
host = "127.0.0.1"
port = {port}

[logging]
format = "PLAIN"
level = "INFO"
[[logging.sinks]]
sink_type = "CONSOLE"

[plugins]
dir = "plugins"
allow_upload = true

[hub]
host = "127.0.0.1"
port = 0
"#
    )
}

/// A single server on SQLite in `dir`, as the dev config has it.
pub fn start_server(dir: &Path, binary: &Path) -> Server {
    let port = free_port();
    let config = format!(
        r#"{}
[db.main]
filename = "main.db"

[director]
# Every plugin single-threaded (`--threads 1`): the smallest set-up works too.
plugin_threads = 1
spool_dir = "scenes"
nodes_dir = "nodes"
files_dir = "files"
"#,
        base_config(port)
    );
    start_with(dir, binary, &config, port, &[])
}

/// A server in `dir` with `config` (its `[http]` on `port`) and extra
/// environment variables; returns once it listens.
pub fn start_with(
    dir: &Path,
    binary: &Path,
    config: &str,
    port: u16,
    env: &[(&str, &str)],
) -> Server {
    let server = spawn(dir, binary, config, port, env);
    wait_for_port(port, "the server");
    server
}

/// Like [`start_with`], without waiting.
pub fn spawn(dir: &Path, binary: &Path, config: &str, port: u16, env: &[(&str, &str)]) -> Server {
    std::fs::write(dir.join("config.toml"), config).unwrap();
    let child = Command::new(binary)
        .args(["--config", "config.toml"])
        .current_dir(dir)
        .env_remove("FLWRS_INSTANCE_ID")
        .env_remove("FLWRS_CLUSTER_SECRET")
        .env_remove("FLWRS_CLUSTER_ADVERTISE")
        .envs(env.iter().copied())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    Server {
        child,
        base: format!("http://127.0.0.1:{port}/api"),
    }
}

/// Runs a server in `dir` with `config` that's expected to stop on its own
/// (refusing to start): its exit status and everything it wrote.
pub fn run_to_exit(dir: &Path, binary: &Path, config: &str) -> (ExitStatus, String) {
    std::fs::write(dir.join("config.toml"), config).unwrap();
    let mut child = Command::new(binary)
        .args(["--config", "config.toml"])
        .current_dir(dir)
        .env_remove("FLWRS_INSTANCE_ID")
        .env_remove("FLWRS_CLUSTER_SECRET")
        .env_remove("FLWRS_CLUSTER_ADVERTISE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + START_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the server didn't stop on its own");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    (status, text)
}

/// How long a REST call may take, its answer read: a call that hangs fails
/// the test, naming the call, instead of holding it until it's killed.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// A REST call: the status and the JSON answer.
pub async fn call(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut request = client.request(method.clone(), url).timeout(CALL_TIMEOUT);
    if let Some(body) = body {
        request = request
            .header("content-type", "application/json")
            .body(body.to_string());
    }
    let response = request
        .send()
        .await
        .unwrap_or_else(|e| panic!("{method} {url}: {e}"));
    let status = response.status().as_u16();
    let text = response
        .text()
        .await
        .unwrap_or_else(|e| panic!("{method} {url}: its answer: {e}"));
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

/// Waits until `server` answers its readiness probe with 200; the answer.
pub async fn wait_ready(client: &reqwest::Client, server: &Server) -> Value {
    let deadline = Instant::now() + START_TIMEOUT;
    let url = format!("{}/health/ready", server.base);
    let mut last = None;
    while Instant::now() < deadline {
        if let Ok(response) = client.get(&url).send().await {
            let status = response.status().as_u16();
            let text = response.text().await.unwrap_or_default();
            let body: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
            if status == 200 {
                return body;
            }
            last = Some((status, body));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{url} never ready; last answer {last:?}");
}

/// Asks `server` to stop as a service manager would (SIGTERM) and waits
/// until it has.
#[cfg(unix)]
pub fn stop_gracefully(server: &mut Server) {
    let pid = server.child.id().to_string();
    let status = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(status.success(), "kill -TERM {pid}");
    let deadline = Instant::now() + START_TIMEOUT;
    while server.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the server didn't stop");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Freezes the server (SIGSTOP) or lets it go on (SIGCONT), as a stalled
/// machine or a long pause would.
#[cfg(unix)]
pub fn pause(server: &Server, paused: bool) {
    pause_process(server.child.id(), paused);
}

/// The same for any process, e.g. a plugin a server started.
#[cfg(unix)]
pub fn pause_process(pid: u32, paused: bool) {
    let pid = pid.to_string();
    let signal = if paused { "-STOP" } else { "-CONT" };
    let status = Command::new("kill").args([signal, &pid]).status().unwrap();
    assert!(status.success(), "kill {signal} {pid}");
}

/// A name no earlier run used (schemas, databases): lowercase, digits, `_`.
pub fn unique_name(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}_{nanos:x}_{}", std::process::id())
}

/// A plugin package (ZIP) in `out`: built with trellis, or the one built
/// ahead ([`built`]).
pub fn package(plugin: &str, out: &Path) -> PathBuf {
    let Some(built) = built() else {
        return build_package(plugin, out, &target_dir(plugin));
    };
    let folder = built.join(plugin);
    let zip = std::fs::read_dir(&folder)
        .unwrap_or_else(|e| panic!("{}: {e} (is {plugin} in builds.rs?)", folder.display()))
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|e| e == "zip"))
        .unwrap_or_else(|| panic!("no package in {}", folder.display()));
    let path = out.join(zip.file_name().unwrap());
    std::fs::create_dir_all(out).unwrap();
    std::fs::copy(&zip, &path).unwrap();
    path
}

/// Builds a plugin package into `out`, in the target folder `target`.
pub fn build_package(plugin: &str, out: &Path, target: &Path) -> PathBuf {
    let options = flwrs_trellis::package::PackageOptions {
        dir: root().join("plugins").join(plugin),
        targets: vec![],
        target: None,
        flavor: None,
        release: false,
        out: Some(out.to_path_buf()),
        config: None,
        target_dir: Some(target.to_path_buf()),
    };
    // Tests run as processes of their own, several packaging the same plugin
    // at once: one build per folder at a time (cargo's own lock doesn't
    // cover the packing that reads its output).
    std::fs::create_dir_all(target).unwrap();
    let lock = std::fs::File::create(target.join(".e2e-package.lock")).unwrap();
    lock.lock().unwrap();
    let path = flwrs_trellis::package::package(&options)
        .unwrap_or_else(|e| panic!("packaging {plugin}: {e}"))
        .path;
    drop(lock);
    path
}

/// Installs a package (multipart upload, built by hand).
pub async fn install(client: &reqwest::Client, base: &str, zip: &Path) {
    let boundary = "flwrs-e2e-boundary";
    let mut body = format!(
        "--{boundary}\r\ncontent-disposition: form-data; name=\"file\"; filename=\"{}\"\r\ncontent-type: application/zip\r\n\r\n",
        zip.file_name().unwrap().to_string_lossy()
    )
    .into_bytes();
    body.extend(std::fs::read(zip).unwrap());
    body.extend(format!("\r\n--{boundary}--\r\n").into_bytes());
    let response = client
        .post(format!("{base}/plugins"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    assert!(
        status == 201 || status == 200,
        "installing {}: {status} {}",
        zip.display(),
        response.text().await.unwrap()
    );
}
