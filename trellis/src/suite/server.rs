//! The flwrs server on the target: its config, starting and stopping it,
//! its REST API.

use super::machine::{Shell, quote};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{Duration, Instant};

/// The server's management API port on the target.
pub const API_PORT: u16 = 8070;

/// What `deploy` leaves for `run` (`.state/<target>.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    /// The server's `[http.auth] secret_key` and `[plugins] admin_token`.
    pub secret: String,
    pub admin: String,
    #[serde(default)]
    pub build: Value,
    #[serde(default)]
    pub facts: Value,
    #[serde(default)]
    pub sizes: Value,
    #[serde(default)]
    pub deploy_start_s: f64,
}

pub fn new_secret(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).expect("the OS has random numbers");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The server's config: the API on every address, logs at WARN, data
/// under `.data/`, defaults otherwise.
pub fn config(secret: &str, admin: &str) -> String {
    format!(
        r#"# Written by trellis suite deploy: the benchmark suite's server.
[http]
host = "0.0.0.0"
port = {API_PORT}

[http.auth]
secret_key = "{secret}"

[logging]
format = "PLAIN"
level = "WARN"
[[logging.sinks]]
sink_type = "CONSOLE"

[db.main]
filename = ".data/main.db"

[plugins]
dir = ".data/plugins"
allow_upload = true
admin_token = "{admin}"

[hub]
host = "127.0.0.1"
port = 0

[director]
spool_dir = ".data/scenes"
nodes_dir = ".data/nodes"
files_dir = ".data/files"
"#
    )
}

pub struct Server {
    shell: Shell,
    secret: String,
    admin: String,
    base: String,
    http: reqwest::Client,
    pid: Option<u32>,
}

impl Server {
    pub fn new(shell: Shell, state: &State) -> Self {
        let base = format!("http://{}:{API_PORT}/api", shell.machine.address);
        Self {
            shell,
            secret: state.secret.clone(),
            admin: state.admin.clone(),
            base,
            http: reqwest::Client::new(),
            pid: None,
        }
    }

    /// Stops any server on the target (one left by a run that broke off).
    pub async fn stop_all(&self) {
        self.shell
            .try_run("pkill -TERM -x flwrs-app; sleep 1; pkill -KILL -x flwrs-app; true")
            .await;
    }

    /// Starts the server; how long until its API answered (s).
    pub async fn start(&mut self) -> Result<f64> {
        let t0 = Instant::now();
        let pid = self
            .shell
            .run(&format!(
                "cd {} && (nohup bin/flwrs-app --config config.toml >> server.log 2>&1 & echo $!)",
                self.shell.dir()
            ))
            .await?;
        self.pid = Some(pid.trim().parse()?);
        loop {
            if self.api("GET", "/auth/session", None).await.is_ok() {
                return Ok(t0.elapsed().as_secs_f64());
            }
            if t0.elapsed() > Duration::from_secs(60) {
                bail!("the server didn't answer within 60 s (see server.log on the target)");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn stop(&mut self) {
        if let Some(pid) = self.pid.take() {
            self.shell
                .try_run(&format!(
                    "kill -TERM {pid}; for i in $(seq 1 100); do kill -0 {pid} 2>/dev/null || exit 0; sleep 0.1; done; kill -KILL {pid}"
                ))
                .await;
        }
    }

    pub async fn api(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        self.request(method, path, body, None, Duration::from_secs(60))
            .await
    }

    /// A request with a JSON body, or raw bytes; the JSON answer (null if
    /// empty).
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        raw: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<Value> {
        let mut req = self
            .http
            .request(method.parse()?, format!("{}{path}", self.base))
            .bearer_auth(&self.secret)
            .timeout(timeout);
        if let Some(b) = body {
            req = req
                .header("content-type", "application/json")
                .body(serde_json::to_vec(&b)?);
        } else if let Some(r) = raw {
            req = req
                .header("content-type", "application/octet-stream")
                .body(r);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            bail!("{method} {path}: {status} {text}");
        }
        Ok(if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text)?
        })
    }

    /// Installs a package already on the target (uploaded from there).
    pub async fn install(&self, zip_name: &str) -> Result<()> {
        let out = self
            .shell
            .try_run(&format!(
                "cd {} && curl -s -o /dev/stderr -w '%{{http_code}}' -H 'authorization: Bearer {}' \
                 -H 'x-flwrs-admin-token: {}' -F file=@packages/{} http://127.0.0.1:{API_PORT}/api/plugins",
                self.shell.dir(),
                self.secret,
                self.admin,
                quote(zip_name)
            ))
            .await;
        if !matches!(out.trim(), "200" | "201") {
            bail!("installing {zip_name}: {out}");
        }
        Ok(())
    }
}
