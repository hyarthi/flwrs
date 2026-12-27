//! (feature `nats`) NATS for the NATS plugins (the source, the sink and the
//! request transform): the connection settings ([`ConnectionArgs`] on the
//! command line, [`ConnectionForm`] in the launch args' JSON) → an
//! async-nats client ([`ConnectionForm::connect`]: credentials files,
//! nkeys, tokens, user and password, TLS through rustls on aws-lc-rs), the
//! launch-args schema's parts ([`parts`]), what messages become in payloads
//! ([`values`]: headers, times, field definitions), subjects and their
//! wildcards ([`subject`]), and the `codec` setting's JSON ([`codec`]).

pub mod codec;
pub mod parts;
pub mod request;
pub mod subject;
pub mod values;

pub use async_nats;

use clap::Args as ClapArgs;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The token (a secret: never on the command line).
pub const TOKEN_ENV: &str = "NATS_TOKEN";
/// The password of `user`.
pub const PASSWORD_ENV: &str = "NATS_PASSWORD";
/// An nkey seed (`SU…`): the client signs the server's nonce with it.
pub const NKEY_SEED_ENV: &str = "NATS_NKEY_SEED";
/// Set by the server for a node running on several instances at once (a
/// spread scene): this instance's id.
pub const SPREAD_ENV: &str = "FLWRS_SPREAD";

/// The launch args the connection takes (keys of the launch args' JSON).
pub const KEYS: [&str; 9] = [
    "url",
    "user",
    "credentials",
    "tls",
    "tls_ca",
    "tls_cert",
    "tls_key",
    "connect_timeout_ms",
    "api_timeout_ms",
];

/// This node runs on several instances (`FLWRS_SPREAD` set, not empty).
pub fn spread() -> bool {
    std::env::var(SPREAD_ENV).is_ok_and(|v| !v.is_empty())
}

/// The connection's flags, flattened into each plugin's clap `Args`.
#[derive(ClapArgs, Debug, Clone)]
pub struct ConnectionArgs {
    /// The server(s): nats:// or tls:// URLs, comma-separated
    #[arg(long)]
    pub url: String,
    /// User name (its password comes from NATS_PASSWORD)
    #[arg(long)]
    pub user: Option<String>,
    /// Uploaded .creds file: a user JWT and its nkey seed (NATS accounts)
    #[arg(long)]
    pub credentials: Option<PathBuf>,
    /// TLS: auto (as the server and the URLs say), required, or first (TLS before the server's INFO)
    #[arg(long, default_value = "auto")]
    pub tls: String,
    /// Uploaded PEM file: the CA(s) of the server's certificate
    #[arg(long)]
    pub tls_ca: Option<PathBuf>,
    /// Uploaded PEM file: a client certificate (mTLS)
    #[arg(long)]
    pub tls_cert: Option<PathBuf>,
    /// Uploaded PEM file: the client certificate's key
    #[arg(long)]
    pub tls_key: Option<PathBuf>,
    /// How long one connection attempt may take
    #[arg(long, default_value_t = 10_000)]
    pub connect_timeout_ms: u64,
    /// How long JetStream calls (and their acknowledgements) may take
    #[arg(long, default_value_t = 10_000)]
    pub api_timeout_ms: u64,
}

impl ConnectionArgs {
    /// The fields as the launch args' JSON has them.
    pub fn form_into(&self, out: &mut Map<String, Json>) {
        out.insert("url".into(), json!(self.url));
        out.insert("tls".into(), json!(self.tls));
        out.insert("connect_timeout_ms".into(), json!(self.connect_timeout_ms));
        out.insert("api_timeout_ms".into(), json!(self.api_timeout_ms));
        if let Some(user) = &self.user {
            out.insert("user".into(), json!(user));
        }
        for (key, path) in [
            ("credentials", &self.credentials),
            ("tls_ca", &self.tls_ca),
            ("tls_cert", &self.tls_cert),
            ("tls_key", &self.tls_key),
        ] {
            if let Some(p) = path {
                out.insert(key.into(), json!(p.to_string_lossy()));
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Tls {
    /// As the URLs (`tls://`) and the server say.
    #[default]
    Auto,
    Required,
    /// The TLS handshake before the server's INFO (servers set to
    /// `handshake_first`).
    First,
}

fn default_timeout() -> u64 {
    10_000
}

/// The connection's part of the launch args (uploads by name: paths
/// relative to the folder they are in).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionForm {
    pub url: String,
    pub user: Option<String>,
    pub credentials: Option<String>,
    #[serde(default)]
    pub tls: Tls,
    pub tls_ca: Option<String>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    #[serde(default = "default_timeout")]
    pub connect_timeout_ms: u64,
    #[serde(default = "default_timeout")]
    pub api_timeout_ms: u64,
}

/// The connection's secrets, from the environment.
#[derive(Debug, Clone, Default)]
pub struct Secrets {
    pub token: Option<String>,
    pub password: Option<String>,
    pub nkey_seed: Option<String>,
}

impl Secrets {
    pub fn from_env() -> Secrets {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        Secrets {
            token: var(TOKEN_ENV),
            password: var(PASSWORD_ENV),
            nkey_seed: var(NKEY_SEED_ENV),
        }
    }
}

/// Whether to wait for the server at the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Return a client at once and keep trying in the background (a plugin:
    /// it starts while the server is down).
    Background,
    /// One attempt (a pre-flight check).
    Once,
}

impl ConnectionForm {
    /// Takes the connection's fields out of `launch_args` (the rest is the
    /// plugin's), with every problem. Secrets given as launch args are
    /// dropped: they come from the environment.
    pub fn take(launch_args: &mut Map<String, Json>) -> Result<ConnectionForm, Vec<String>> {
        let mut part = Map::new();
        for key in KEYS {
            if let Some(v) = launch_args.remove(key) {
                part.insert(key.into(), v);
            }
        }
        for secret in ["token", "password", "nkey_seed"] {
            launch_args.remove(secret);
        }
        let form: ConnectionForm = serde_json::from_value(Json::Object(part))
            .map_err(|e| vec![format!("connection: {e}")])?;
        let problems = form.check();
        if problems.is_empty() {
            Ok(form)
        } else {
            Err(problems)
        }
    }

    /// The servers, as the URL lists them.
    pub fn servers(&self) -> Vec<String> {
        self.url
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    pub fn check(&self) -> Vec<String> {
        let mut problems = vec![];
        let servers = self.servers();
        if servers.is_empty() {
            problems.push("url: no server".into());
        }
        for server in &servers {
            if let Err(e) = server.parse::<async_nats::ServerAddr>() {
                problems.push(format!("url: {server}: {e}"));
            }
        }
        if self.tls_cert.is_some() != self.tls_key.is_some() {
            problems.push("tls_cert and tls_key go together (mTLS)".into());
        }
        for (key, ms) in [
            ("connect_timeout_ms", self.connect_timeout_ms),
            ("api_timeout_ms", self.api_timeout_ms),
        ] {
            if ms == 0 {
                problems.push(format!("{key} must be at least 1"));
            }
        }
        problems
    }

    /// The problems with the secrets the environment gives: one way of
    /// signing in at most.
    pub fn auth_problems(&self, secrets: &Secrets) -> Vec<String> {
        let ways: Vec<&str> = [
            ("credentials", self.credentials.is_some()),
            ("an nkey seed", secrets.nkey_seed.is_some()),
            ("a token", secrets.token.is_some()),
            ("user", self.user.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, set)| set.then_some(name))
        .collect();
        let mut problems = vec![];
        if ways.len() > 1 {
            problems.push(format!("one way of signing in, not {}", ways.join(" and ")));
        }
        if secrets.password.is_some() && self.user.is_none() {
            problems.push(format!("{PASSWORD_ENV} is set without a user"));
        }
        problems
    }

    pub fn connect_timeout(&self) -> Duration {
        Duration::from_millis(self.connect_timeout_ms)
    }

    pub fn api_timeout(&self) -> Duration {
        Duration::from_millis(self.api_timeout_ms)
    }

    /// The client, with uploads in `dir`. `name` is how the server lists
    /// the connection.
    pub async fn connect(
        &self,
        dir: &Path,
        secrets: &Secrets,
        name: &str,
        start: Start,
    ) -> Result<async_nats::Client, String> {
        let problems = self.auth_problems(secrets);
        if !problems.is_empty() {
            return Err(problems.join("; "));
        }
        let mut options = async_nats::ConnectOptions::new()
            .name(name)
            .connection_timeout(Duration::from_millis(self.connect_timeout_ms))
            .request_timeout(Some(self.api_timeout()))
            .tls_client_config(self.tls_config(dir)?)
            .event_callback(|event| async move {
                match event {
                    async_nats::Event::Connected => log::info!("NATS: connected"),
                    async_nats::Event::Disconnected => log::warn!("NATS: disconnected"),
                    other => log::debug!("NATS: {other}"),
                }
            });
        match self.tls {
            Tls::Auto => options = options.tls_optional(),
            Tls::Required => options = options.require_tls(true),
            Tls::First => options = options.require_tls(true).tls_first(),
        }
        if let Some(file) = &self.credentials {
            let path = dir.join(file);
            options = options
                .credentials_file(&path)
                .await
                .map_err(|e| format!("credentials {}: {e}", path.display()))?;
        }
        if let Some(seed) = &secrets.nkey_seed {
            options = options.nkey(seed.clone());
        }
        if let Some(token) = &secrets.token {
            options = options.token(token.clone());
        }
        if let Some(user) = &self.user {
            options = options
                .user_and_password(user.clone(), secrets.password.clone().unwrap_or_default());
        }
        if start == Start::Background {
            options = options.retry_on_initial_connect();
        } else {
            options = options.max_reconnects(1);
        }
        let servers = self
            .servers()
            .iter()
            .map(|s| s.parse::<async_nats::ServerAddr>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("url: {e}"))?;
        options
            .connect(servers)
            .await
            .map_err(|e| format!("NATS {}: {e}", self.url))
    }

    /// The JetStream context on `client`, its calls bounded by
    /// `api_timeout_ms`.
    pub fn jetstream(&self, client: async_nats::Client) -> async_nats::jetstream::Context {
        async_nats::jetstream::ContextBuilder::new()
            .timeout(self.api_timeout())
            .build(client)
    }

    /// The rustls config (aws-lc-rs): the CA upload's certificates, else the
    /// public roots; a client certificate if uploaded.
    fn tls_config(&self, dir: &Path) -> Result<rustls::ClientConfig, String> {
        let bad = |what: &str, path: &Path, e: &dyn std::fmt::Display| {
            format!("{what} {}: {e}", path.display())
        };
        let mut roots = rustls::RootCertStore::empty();
        match &self.tls_ca {
            Some(ca) => {
                let ca = dir.join(ca);
                for cert in
                    CertificateDer::pem_file_iter(&ca).map_err(|e| bad("tls_ca", &ca, &e))?
                {
                    roots
                        .add(cert.map_err(|e| bad("tls_ca", &ca, &e))?)
                        .map_err(|e| bad("tls_ca", &ca, &e))?;
                }
            }
            None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        }
        let builder = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::aws_lc_rs::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots);
        match (&self.tls_cert, &self.tls_key) {
            (Some(cert), Some(key)) => {
                let (cert, key) = (dir.join(cert), dir.join(key));
                let chain = CertificateDer::pem_file_iter(&cert)
                    .map_err(|e| bad("tls_cert", &cert, &e))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| bad("tls_cert", &cert, &e))?;
                let key =
                    PrivateKeyDer::from_pem_file(&key).map_err(|e| bad("tls_key", &key, &e))?;
                builder
                    .with_client_auth_cert(chain, key)
                    .map_err(|e| format!("client certificate: {e}"))
            }
            _ => Ok(builder.with_no_client_auth()),
        }
    }
}

/// Waits up to `within` for a client connecting in the background to reach
/// its server (a flush answered); whether it did. Plugins that refuse work
/// while disconnected wait so at their start, so the first events don't
/// race the connection.
pub async fn wait_connected(client: &async_nats::Client, within: Duration) -> bool {
    matches!(
        tokio::time::timeout(within, client.flush()).await,
        Ok(Ok(()))
    )
}

/// A pre-flight check's view of a stream: there (`None`), missing (a
/// permanent problem: `what` names it) or not known (the server didn't
/// answer: retryable).
pub async fn check_stream(
    js: &async_nats::jetstream::Context,
    stream: &str,
    what: &str,
) -> Option<crate::configurator::Problem> {
    use crate::configurator::Problem;
    use async_nats::jetstream::context::GetStreamErrorKind;
    match js.get_stream(stream).await {
        Ok(_) => None,
        Err(e) => match e.kind() {
            GetStreamErrorKind::JetStream(j)
                if j.error_code() == async_nats::jetstream::ErrorCode::STREAM_NOT_FOUND =>
            {
                Some(Problem::permanent(format!("{what} doesn't exist")))
            }
            GetStreamErrorKind::EmptyName | GetStreamErrorKind::InvalidStreamName => {
                Some(Problem::permanent(format!("{what}: {e}")))
            }
            _ => Some(Problem::retryable(format!("{what}: {e}"))),
        },
    }
}

/// A pre-flight check's connection: one attempt (a server that doesn't
/// answer: retryable), and its JetStream context.
pub async fn preflight_connect(
    form: &ConnectionForm,
    dir: &Path,
) -> Result<(async_nats::Client, async_nats::jetstream::Context), crate::configurator::Problem> {
    let secrets = Secrets::from_env();
    let problems = form.auth_problems(&secrets);
    if !problems.is_empty() {
        return Err(crate::configurator::Problem::permanent(problems.join("; ")));
    }
    let client = form
        .connect(dir, &secrets, "flwrs-preflight", Start::Once)
        .await
        .map_err(crate::configurator::Problem::retryable)?;
    let js = form.jetstream(client.clone());
    Ok((client, js))
}

/// Tests: the server `FLWRS_TEST_NATS` names (`nats://host:port`, plain
/// TCP, with JetStream), if set.
pub fn test_url() -> Option<String> {
    std::env::var("FLWRS_TEST_NATS")
        .ok()
        .filter(|v| !v.is_empty())
}

/// Tests: a name of its own for what a test makes on the server
/// (`test_<ulid>`-like: letters and digits, as stream and bucket names take
/// them).
pub fn test_name() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "test_{}_{time:x}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

/// Tests: streams a test made on the `FLWRS_TEST_NATS` server (KV buckets
/// and object stores are streams too: `KV_<bucket>`, `OBJ_<bucket>`),
/// deleted when it's dropped, a failed test's too (on a thread and runtime
/// of its own, 15 s at most).
pub struct TestStreams {
    url: String,
    streams: Vec<String>,
}

impl TestStreams {
    pub fn new(url: &str) -> TestStreams {
        TestStreams {
            url: url.to_string(),
            streams: vec![],
        }
    }

    /// Deletes `stream` at the end.
    pub fn add(&mut self, stream: impl Into<String>) -> &mut Self {
        self.streams.push(stream.into());
        self
    }
}

impl Drop for TestStreams {
    fn drop(&mut self) {
        let (url, streams) = (self.url.clone(), std::mem::take(&mut self.streams));
        let job = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async {
                let work = async {
                    let client = async_nats::connect(url.as_str()).await.ok()?;
                    let js = async_nats::jetstream::new(client);
                    for stream in streams {
                        let _ = js.delete_stream(&stream).await;
                    }
                    Some(())
                };
                let _ = tokio::time::timeout(Duration::from_secs(15), work).await;
            });
        });
        let _ = job.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(j: Json) -> Result<ConnectionForm, Vec<String>> {
        let Json::Object(mut map) = j else { panic!() };
        ConnectionForm::take(&mut map)
    }

    #[test]
    fn settings_are_checked() {
        let f = form(json!({"url": "nats://a:4222, tls://b:4443"})).unwrap();
        assert_eq!(f.servers(), ["nats://a:4222", "tls://b:4443"]);
        assert_eq!((f.tls, f.api_timeout_ms), (Tls::Auto, 10_000));
        let e =
            form(json!({"url": " , ", "tls_cert": "c.pem", "connect_timeout_ms": 0})).unwrap_err();
        assert_eq!(e.len(), 3, "{e:?}");
        assert!(form(json!({"url": "nats://a", "tls": "maybe"})).is_err());
        // The other keys stay for the plugin; secrets are dropped.
        let mut map = json!({"url": "nats://a", "mode": "core", "token": "t"})
            .as_object()
            .unwrap()
            .clone();
        ConnectionForm::take(&mut map).unwrap();
        assert_eq!(Json::Object(map), json!({"mode": "core"}));
    }

    #[test]
    fn one_way_of_signing_in() {
        let f = form(json!({"url": "nats://a", "user": "u"})).unwrap();
        let secrets = Secrets {
            token: Some("t".into()),
            ..Default::default()
        };
        assert_eq!(f.auth_problems(&secrets).len(), 1);
        let f = form(json!({"url": "nats://a"})).unwrap();
        let secrets = Secrets {
            password: Some("p".into()),
            ..Default::default()
        };
        assert_eq!(
            f.auth_problems(&secrets),
            ["NATS_PASSWORD is set without a user"]
        );
    }

    #[tokio::test]
    async fn an_unreachable_server_fails_once_and_not_in_the_background() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let f = form(json!({"url": format!("nats://127.0.0.1:{port}"), "connect_timeout_ms": 500}))
            .unwrap();
        let dir = Path::new(".");
        assert!(
            f.connect(dir, &Secrets::default(), "t", Start::Once)
                .await
                .is_err()
        );
        let client = f
            .connect(dir, &Secrets::default(), "t", Start::Background)
            .await
            .unwrap();
        assert_ne!(
            client.connection_state(),
            async_nats::connection::State::Connected
        );
    }

    #[tokio::test]
    async fn connects_to_the_test_server() {
        let Some(url) = test_url() else { return };
        let f = form(json!({"url": url})).unwrap();
        let client = f
            .connect(Path::new("."), &Secrets::default(), "t", Start::Once)
            .await
            .unwrap();
        client.flush().await.unwrap();
    }
}
