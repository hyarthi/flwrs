//! `[cluster]`: cluster mode, this instance's identity, how instances reach
//! each other, and lease timings.

use crate::modules::duration::parse_duration;
use flwrs_core::config::{self, main_config};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

/// Where the instance id can come from besides the config: deployments set
/// it per instance (e.g. a pod's name), which a shared config file can't.
pub(crate) const INSTANCE_ID_ENV: &str = "FLWRS_INSTANCE_ID";
/// The cluster secret, when neither `secret` nor `secret_file` is set.
pub(crate) const SECRET_ENV: &str = "FLWRS_CLUSTER_SECRET";
/// The advertised host, over `[cluster.internal] advertise` (e.g. a pod's IP).
pub(crate) const ADVERTISE_ENV: &str = "FLWRS_CLUSTER_ADVERTISE";
/// The longest instance id accepted.
const MAX_ID_LEN: usize = 128;
/// The shortest secret accepted.
const MIN_SECRET_LEN: usize = 16;
/// The shortest lease accepted.
const MIN_LEASE_TTL: Duration = Duration::from_secs(3);

/// The section as written. Strict: an unknown key is an error.
#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ClusterConfig {
    /// Cluster mode: several servers sharing a Postgres or MySQL / MariaDB
    /// backbone. Builds with the `cluster` feature only (the `cluster` and
    /// `full` flavours). Every store the server uses must then be a shared
    /// one (Postgres, MySQL / MariaDB): SQLite stores are refused.
    pub enabled: bool,
    /// This instance's id, unique in the cluster: letters, digits, `.`, `_`
    /// and `-`, at most 128 characters. `FLWRS_INSTANCE_ID` overrides it.
    /// Required in cluster mode (there's no default: host names aren't
    /// reliably unique in container set-ups).
    pub instance_id: Option<String>,
    /// The secret every instance signs its cluster messages with (16 bytes
    /// or more, the same on every instance). Prefer `secret_file` or
    /// `FLWRS_CLUSTER_SECRET`. Required in cluster mode.
    pub secret: Option<String>,
    /// A file holding the secret (trimmed).
    #[schema(value_type = Option<String>)]
    pub secret_file: Option<PathBuf>,
    /// This instance's labels (for placement later): names of letters,
    /// digits, `.`, `_`, `-` and `/`, values of letters, digits, `.`, `_`
    /// and `-`, at most 63 characters each.
    pub labels: BTreeMap<String, String>,
    /// How long a lease lasts without a renewal (on the database's clock):
    /// roughly how long an instance's work waits to be taken over after it
    /// dies. At least `3s`.
    pub lease_ttl: String,
    /// How often leases are renewed and the heartbeat written: at most a
    /// third of `lease_ttl`.
    pub lease_renew_every: String,
    /// How often the cluster's change counter is read, beside the messages
    /// other instances send when something changes (a backup for lost ones).
    pub check_every: String,
    /// At shutdown, how long this instance waits for its scenes to stop
    /// (each released to its next owner as it stops) before it leaves
    /// anyway. At least `1s`.
    pub drain_timeout: String,
    /// The channel instances talk to each other on (UDP: change notices).
    pub internal: InternalConfig,
    /// `[cluster.files]`: where every instance keeps and finds the files
    /// uploaded to nodes (and later plugin packages). Required in cluster
    /// mode. A location as the file plugins take it, by `type`: `local` (a
    /// `root` folder every instance mounts), `s3`, `gcs`, `azure`; plus
    /// `secret` / `secret_file` (S3's secret access key, Azure's key, SAS
    /// token or client secret), `credentials_file` (a GCS service account's
    /// JSON key), `ca` (a PEM file of CAs to trust besides the system's) and
    /// `grace` (how long an unused file is kept before it's deleted,
    /// default `1h`).
    #[schema(value_type = Option<Object>)]
    pub files: Option<serde_json::Map<String, serde_json::Value>>,
    /// `[cluster.remote_plugins]`: whether remote plugins may be sent to
    /// this instance directly.
    pub remote_plugins: RemotePluginsConfig,
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            instance_id: None,
            secret: None,
            secret_file: None,
            labels: BTreeMap::new(),
            lease_ttl: "15s".into(),
            lease_renew_every: "5s".into(),
            check_every: "5s".into(),
            drain_timeout: "60s".into(),
            internal: InternalConfig::default(),
            files: None,
            remote_plugins: RemotePluginsConfig::default(),
        }
    }
}

/// `[cluster.internal]`.
#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct InternalConfig {
    /// The address to listen on.
    pub host: String,
    /// The UDP port to listen on (0: a free one, tests).
    pub port: u16,
    /// The host other instances reach this one at (an address or a name).
    /// `FLWRS_CLUSTER_ADVERTISE` overrides it. Required when `host` is a
    /// wildcard (`0.0.0.0`, `::`).
    pub advertise: Option<String>,
}

impl Default for InternalConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".into(),
            port: 7402,
            advertise: None,
        }
    }
}

/// `[cluster.remote_plugins]`. A remote plugin may connect to any
/// instance; one whose node runs elsewhere is redirected there (if it
/// follows redirects and the instance running it takes them) or proxied.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RemotePluginsConfig {
    /// Plugins may be redirected to this instance's hub. Turn it off where
    /// plugins can't reach the instance on its own (several instances
    /// behind one address, e.g. a Kubernetes ingress or a load balancer
    /// without stickiness): its nodes' plugins are then proxied to it by
    /// whichever instance they reach. Set it the same in every instance's
    /// config to decide for the whole cluster.
    pub redirect: bool,
    /// The host plugins reach this instance's hub at, when it isn't the
    /// advertised one (`[cluster.internal] advertise`).
    pub host: Option<String>,
    /// The port plugins reach the hub's plain listener at (default: its
    /// own, `[hub] port`), e.g. behind a NAT or a node port.
    pub port: Option<u16>,
    /// The same for the TLS listener (default: `[hub.tls] port`).
    pub tls_port: Option<u16>,
}

impl Default for RemotePluginsConfig {
    fn default() -> Self {
        Self {
            redirect: true,
            host: None,
            port: None,
            tls_port: None,
        }
    }
}

/// Cluster mode, checked and resolved.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClusterSettings {
    pub instance_id: String,
    pub secret: Vec<u8>,
    pub labels: BTreeMap<String, String>,
    pub lease_ttl: Duration,
    pub renew_every: Duration,
    pub check_every: Duration,
    /// How long a shutdown waits for its scenes to stop.
    pub drain_timeout: Duration,
    /// Where the internal channel listens.
    pub internal: SocketAddr,
    /// The host others reach this instance at.
    pub advertise: String,
    /// The shared files.
    pub files: FilesSettings,
    /// `[cluster.remote_plugins]` (its host checked not to be blank).
    pub remote_plugins: RemotePluginsConfig,
}

/// `[cluster.files]`, checked: the location's own settings (checked, read
/// as `flwrs_plugin_kit::storage::LocationConfig`) and its secrets.
#[derive(Clone, PartialEq)]
pub(crate) struct FilesSettings {
    pub location: serde_json::Value,
    pub secret: Option<String>,
    pub credentials: Option<String>,
    pub ca: Option<Vec<u8>>,
    /// How long a file no row names is kept.
    pub grace: Duration,
    /// Plugin packages installed into the shared store (else each instance
    /// keeps its own installs).
    pub share_packages: bool,
    /// The local copies of shared packages kept at most (`None`: no limit).
    pub max_package_cache_bytes: Option<u64>,
    /// The local copies of uploaded files kept at most (`None`: no limit).
    pub max_upload_cache_bytes: Option<u64>,
}

impl std::fmt::Debug for FilesSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilesSettings")
            .field("location", &self.location)
            .field("grace", &self.grace)
            .field("share_packages", &self.share_packages)
            .field("max_package_cache_bytes", &self.max_package_cache_bytes)
            .field("max_upload_cache_bytes", &self.max_upload_cache_bytes)
            .finish_non_exhaustive()
    }
}

/// The shortest `[cluster.files] grace` accepted: an upload writes its
/// file before its row, so a file may go unnamed for a moment.
const MIN_FILES_GRACE: Duration = Duration::from_secs(60);

/// `[cluster.files] max_package_cache_bytes` and `max_upload_cache_bytes`'
/// default: 10 GiB each.
pub(crate) const DEFAULT_CACHE_BYTES: u64 = 10 << 30;

/// Reads `[cluster.files]` (every problem into `problems`).
fn files(
    section: Option<&serde_json::Map<String, serde_json::Value>>,
    problems: &mut Vec<String>,
) -> Option<FilesSettings> {
    let Some(section) = section else {
        problems.push(
            "[cluster.files] is required in cluster mode: where every instance keeps uploaded files (type = \"local\" with a folder every instance mounts, \"s3\", \"gcs\" or \"azure\")".into(),
        );
        return None;
    };
    let mut location = section.clone();
    let mut text = |key: &str, problems: &mut Vec<String>| -> Option<String> {
        match location.remove(key)? {
            serde_json::Value::String(s) => Some(s),
            other => {
                problems.push(format!("[cluster.files] {key}: a string, not {other}"));
                None
            }
        }
    };
    let secret = text("secret", problems);
    let secret_file = text("secret_file", problems);
    let credentials_file = text("credentials_file", problems);
    let ca_file = text("ca", problems);
    let grace_text = text("grace", problems);
    let share_packages = match location.remove("share_packages") {
        None => true,
        Some(serde_json::Value::Bool(b)) => b,
        Some(other) => {
            problems.push(format!(
                "[cluster.files] share_packages: true or false, not {other}"
            ));
            true
        }
    };
    let mut cache_limit = |key: &str, problems: &mut Vec<String>| match location.remove(key) {
        None => Some(DEFAULT_CACHE_BYTES),
        Some(v) => match v.as_u64() {
            Some(0) => None,
            Some(n) => Some(n),
            None => {
                problems.push(format!(
                    "[cluster.files] {key}: a whole number of bytes (0 = no limit), not {v}"
                ));
                None
            }
        },
    };
    let max_package_cache_bytes = cache_limit("max_package_cache_bytes", problems);
    let max_upload_cache_bytes = cache_limit("max_upload_cache_bytes", problems);
    let read = |key: &str, path: Option<String>, problems: &mut Vec<String>| {
        path.and_then(|p| match std::fs::read(&p) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                problems.push(format!("[cluster.files] {key} {p}: {e}"));
                None
            }
        })
    };
    let secret = match (secret, read("secret_file", secret_file, problems)) {
        (Some(_), Some(_)) => {
            problems.push("[cluster.files] set secret or secret_file, not both".into());
            None
        }
        (Some(s), None) => Some(s),
        (None, Some(bytes)) => Some(String::from_utf8_lossy(&bytes).trim().to_string()),
        (None, None) => None,
    };
    let credentials = read("credentials_file", credentials_file, problems)
        .map(|b| String::from_utf8_lossy(&b).into_owned());
    let ca = read("ca", ca_file, problems);
    let grace = match grace_text.as_deref().map(parse_duration) {
        None => Some(Duration::from_secs(3600)),
        Some(Ok(d)) if d < MIN_FILES_GRACE => {
            problems.push(format!(
                "[cluster.files] grace: at least {}s",
                MIN_FILES_GRACE.as_secs()
            ));
            None
        }
        Some(Ok(d)) => Some(d),
        Some(Err(e)) => {
            problems.push(format!("[cluster.files] grace: {e}"));
            None
        }
    };
    let location = serde_json::Value::Object(location);
    #[cfg(feature = "cluster")]
    match serde_json::from_value::<flwrs_plugin_kit::storage::LocationConfig>(location.clone()) {
        Ok(config) => problems.extend(
            config
                .check()
                .into_iter()
                .map(|p| format!("[cluster.files] {p}")),
        ),
        Err(e) => problems.push(format!("[cluster.files] {e}")),
    }
    Some(FilesSettings {
        location,
        secret,
        credentials,
        ca,
        grace: grace?,
        share_packages,
        max_package_cache_bytes,
        max_upload_cache_bytes,
    })
}

/// What the environment says (read by the caller, so tests pass their own).
#[derive(Debug, Default, Clone)]
pub(crate) struct Env {
    pub instance_id: Option<String>,
    pub secret: Option<String>,
    pub advertise: Option<String>,
}

impl Env {
    pub(crate) fn read() -> Self {
        let var = |name| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        Self {
            instance_id: var(INSTANCE_ID_ENV),
            secret: var(SECRET_ENV),
            advertise: var(ADVERTISE_ENV),
        }
    }
}

/// A store the server uses for something, as cluster mode checks it.
#[derive(Debug)]
pub(crate) struct StoreUse {
    /// The setting naming it, e.g. `[db.main] store`.
    pub setting: &'static str,
    pub store: String,
    /// The store's backend, or why it can't be known (an unknown store).
    pub backend: Result<&'static str, String>,
}

/// Reads `[cluster]` (missing = defaults: cluster mode off).
pub(crate) fn read() -> Result<ClusterConfig, String> {
    // Read loosely first, so a broken section is an error instead of the
    // defaults (which `read_struct` falls back to).
    match config::read_struct::<serde_json::Value>(main_config(), &["cluster".to_string()]) {
        None => Ok(ClusterConfig::default()),
        Some(value) => serde_json::from_value(value).map_err(|e| format!("[cluster]: {e}")),
    }
}

impl ClusterConfig {
    /// Checks cluster mode against this build and the stores in use:
    /// `None` when it's off, else the settings. Every problem is reported.
    pub(crate) fn resolve(
        self,
        env: Env,
        stores: &[StoreUse],
        built_with_cluster: bool,
    ) -> Result<Option<ClusterSettings>, Vec<String>> {
        if !self.enabled {
            return Ok(None);
        }
        let mut problems = vec![];
        if !built_with_cluster {
            problems.push(
                "[cluster] enabled: this build has no cluster mode (feature `cluster`: the `cluster` and `full` flavours)"
                    .to_string(),
            );
        }
        let id = env.instance_id.map(|v| (INSTANCE_ID_ENV, v)).or_else(|| {
            self.instance_id
                .clone()
                .map(|v| ("[cluster] instance_id", v))
        });
        let instance_id = match id {
            None => {
                problems.push(format!(
                    "no instance id: set [cluster] instance_id or {INSTANCE_ID_ENV}"
                ));
                None
            }
            Some((from, id)) if !valid_id(&id) => {
                problems.push(format!(
                    "{from} \"{id}\": an instance id is 1–{MAX_ID_LEN} letters, digits, '.', '_' and '-'"
                ));
                None
            }
            Some((_, id)) => Some(id),
        };
        let secret = self.secret(env.secret, &mut problems);
        for (name, value) in &self.labels {
            if name.is_empty() || !valid_label(name, true) || !valid_label(value, false) {
                problems.push(format!(
                    "[cluster] labels: \"{name}\" = \"{value}\": names are 1–63 letters, digits, '.', '_', '-' and '/'; values up to 63 letters, digits, '.', '_' and '-'"
                ));
            }
        }
        let mut duration = |key: &str, text: &str| match parse_duration(text) {
            Ok(d) => Some(d),
            Err(e) => {
                problems.push(format!("[cluster] {key}: {e}"));
                None
            }
        };
        let lease_ttl = duration("lease_ttl", &self.lease_ttl);
        let renew_every = duration("lease_renew_every", &self.lease_renew_every);
        let check_every = duration("check_every", &self.check_every);
        let drain_timeout = duration("drain_timeout", &self.drain_timeout);
        if let Some(d) = drain_timeout
            && d < Duration::from_secs(1)
        {
            problems.push("[cluster] drain_timeout: at least 1s".into());
        }
        if let Some(ttl) = lease_ttl
            && ttl < MIN_LEASE_TTL
        {
            problems.push(format!(
                "[cluster] lease_ttl: at least {}s",
                MIN_LEASE_TTL.as_secs()
            ));
        }
        if let (Some(ttl), Some(renew)) = (lease_ttl, renew_every)
            && renew * 3 > ttl
        {
            problems.push(format!(
                "[cluster] lease_renew_every ({}) must be at most a third of lease_ttl ({})",
                self.lease_renew_every, self.lease_ttl
            ));
        }
        let internal = match self.internal.host.parse::<IpAddr>() {
            Ok(ip) => Some(SocketAddr::new(ip, self.internal.port)),
            Err(_) => {
                problems.push(format!(
                    "[cluster.internal] host \"{}\": an IP address to listen on",
                    self.internal.host
                ));
                None
            }
        };
        let advertise = env
            .advertise
            .or(self.internal.advertise.clone())
            .or_else(|| {
                internal
                    .filter(|a| !a.ip().is_unspecified())
                    .map(|a| a.ip().to_string())
            });
        if advertise.is_none() && internal.is_some() {
            problems.push(format!(
                "[cluster.internal] host \"{}\" listens everywhere: set [cluster.internal] advertise or {ADVERTISE_ENV} (how the other instances reach this one)",
                self.internal.host
            ));
        }
        for used in stores {
            match &used.backend {
                Ok("sqlite") => problems.push(format!(
                    "{} \"{}\" is a SQLite store: cluster mode needs stores every instance shares (Postgres, MySQL / MariaDB)",
                    used.setting, used.store
                )),
                Ok(_) => {}
                Err(e) => problems.push(format!("{}: {e}", used.setting)),
            }
        }
        let files = files(self.files.as_ref(), &mut problems);
        let remote_plugins = self.remote_plugins.clone();
        if let Some(host) = &remote_plugins.host
            && (host.trim().is_empty() || host.trim() != host)
        {
            problems.push(format!(
                "[cluster.remote_plugins] host {host:?}: a host name or an address (IPv6 without brackets)"
            ));
        }
        if remote_plugins.port == Some(0) || remote_plugins.tls_port == Some(0) {
            problems.push("[cluster.remote_plugins] port / tls_port: not 0".into());
        }
        let store_of = |setting: &str| stores.iter().find(|u| u.setting == setting);
        if let (Some(main), Some(cluster)) =
            (store_of("[db.main] store"), store_of("[db.cluster] store"))
            && main.store != cluster.store
        {
            problems.push(format!(
                "[db.cluster] store \"{}\" isn't [db.main]'s (\"{}\"): cluster mode keeps its change counters next to the main database, so both must be in one store",
                cluster.store, main.store
            ));
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        // No problems: every part resolved.
        let (
            Some(instance_id),
            Some(secret),
            Some(lease_ttl),
            Some(renew_every),
            Some(check_every),
            Some(drain_timeout),
            Some(internal),
            Some(advertise),
            Some(files),
        ) = (
            instance_id,
            secret,
            lease_ttl,
            renew_every,
            check_every,
            drain_timeout,
            internal,
            advertise,
            files,
        )
        else {
            unreachable!("a part that didn't resolve reported a problem");
        };
        Ok(Some(ClusterSettings {
            instance_id,
            secret,
            labels: self.labels,
            lease_ttl,
            renew_every,
            check_every,
            drain_timeout,
            internal,
            advertise,
            files,
            remote_plugins,
        }))
    }

    /// `secret`, else `secret_file`'s, else the environment's.
    fn secret(&self, env: Option<String>, problems: &mut Vec<String>) -> Option<Vec<u8>> {
        let (from, text) = match (&self.secret, &self.secret_file) {
            (Some(_), Some(_)) => {
                problems.push("[cluster] set secret or secret_file, not both".into());
                return None;
            }
            (Some(secret), None) => ("[cluster] secret".to_string(), secret.clone()),
            (None, Some(file)) => match std::fs::read_to_string(file) {
                Ok(text) => (format!("[cluster] secret_file {}", file.display()), text),
                Err(e) => {
                    problems.push(format!("[cluster] secret_file {}: {e}", file.display()));
                    return None;
                }
            },
            (None, None) => match env {
                Some(text) => (SECRET_ENV.to_string(), text),
                None => {
                    problems.push(format!(
                        "no cluster secret: set [cluster] secret_file (or secret) or {SECRET_ENV}"
                    ));
                    return None;
                }
            },
        };
        let text = text.trim();
        if text.len() < MIN_SECRET_LEN {
            problems.push(format!(
                "{from}: the cluster secret needs {MIN_SECRET_LEN} bytes or more"
            ));
            return None;
        }
        Some(text.as_bytes().to_vec())
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_label(text: &str, name: bool) -> bool {
    text.len() <= 63
        && text.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') || (name && b == b'/')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "0123456789abcdef";

    fn on(id: Option<&str>) -> ClusterConfig {
        ClusterConfig {
            enabled: true,
            instance_id: id.map(str::to_string),
            secret: Some(SECRET.into()),
            internal: InternalConfig {
                host: "10.0.0.5".into(),
                ..InternalConfig::default()
            },
            files: Some(
                serde_json::json!({"type": "local", "root": "/mnt/flwrs"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
            ..ClusterConfig::default()
        }
    }

    fn used(setting: &'static str, store: &str, backend: &'static str) -> StoreUse {
        StoreUse {
            setting,
            store: store.into(),
            backend: Ok(backend),
        }
    }

    fn shared() -> Vec<StoreUse> {
        vec![
            used("[db.main] store", "pg", "postgres"),
            used("[db.cluster] store", "pg", "postgres"),
            used("[director] queue_store", "my", "mysql"),
        ]
    }

    #[test]
    fn off_needs_nothing() {
        let off = ClusterConfig::default();
        let sqlite = [used("[db.main] store", "sqlite", "sqlite")];
        assert_eq!(off.resolve(Env::default(), &sqlite, false), Ok(None));
    }

    #[test]
    fn resolves_with_defaults() {
        let s = on(Some("a"))
            .resolve(Env::default(), &shared(), true)
            .unwrap()
            .unwrap();
        assert_eq!(s.instance_id, "a");
        assert_eq!(s.secret, SECRET.as_bytes());
        assert_eq!(s.lease_ttl, Duration::from_secs(15));
        assert_eq!(s.renew_every, Duration::from_secs(5));
        assert_eq!(s.check_every, Duration::from_secs(5));
        assert_eq!(s.internal, "10.0.0.5:7402".parse().unwrap());
        assert_eq!(s.advertise, "10.0.0.5", "a specific host is advertised");
        assert_eq!(s.files.location["root"], "/mnt/flwrs");
        assert_eq!(s.files.grace, Duration::from_secs(3600));
        assert!(s.remote_plugins.redirect, "redirects are taken by default");
    }

    #[test]
    fn remote_plugins_settings_are_checked() {
        let mut config = on(Some("a"));
        config.remote_plugins = RemotePluginsConfig {
            redirect: false,
            host: Some("plugins.example.com".into()),
            port: Some(30400),
            tls_port: None,
        };
        let s = config.clone().resolve(Env::default(), &shared(), true);
        assert_eq!(s.unwrap().unwrap().remote_plugins, config.remote_plugins);
        config.remote_plugins.host = Some(" ".into());
        config.remote_plugins.tls_port = Some(0);
        let all = config
            .resolve(Env::default(), &shared(), true)
            .unwrap_err()
            .join("\n");
        assert!(all.contains("[cluster.remote_plugins] host"), "{all}");
        assert!(all.contains("port / tls_port: not 0"), "{all}");
    }

    #[test]
    fn shared_files_are_required_and_checked() {
        let mut config = on(Some("a"));
        config.files = None;
        let problems = config
            .clone()
            .resolve(Env::default(), &shared(), true)
            .unwrap_err();
        assert!(
            problems[0].contains("[cluster.files] is required"),
            "{problems:?}"
        );
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "  s3cret\n").unwrap();
        let section = |v: serde_json::Value| Some(v.as_object().unwrap().clone());
        config.files = section(serde_json::json!({
            "type": "s3", "bucket": "b", "access_key_id": "id",
            "secret_file": key, "grace": "2h",
        }));
        let s = config
            .clone()
            .resolve(Env::default(), &shared(), true)
            .unwrap()
            .unwrap();
        assert_eq!(s.files.secret.as_deref(), Some("s3cret"));
        assert_eq!(s.files.grace, Duration::from_secs(7200));
        assert!(
            !s.files
                .location
                .as_object()
                .unwrap()
                .contains_key("secret_file")
        );
        assert!(
            !format!("{:?}", s.files).contains("s3cret"),
            "secrets stay out of logs"
        );
        config.files = section(serde_json::json!({
            "type": "ftp", "secret": "x", "secret_file": "/nope", "grace": "1s",
        }));
        let all = config
            .resolve(Env::default(), &shared(), true)
            .unwrap_err()
            .join("\n");
        for expected in [
            "[cluster.files] secret_file /nope",
            "[cluster.files] grace: at least 60s",
        ] {
            assert!(all.contains(expected), "{expected:?} in {all}");
        }
        // Locations are read only by builds with cluster mode.
        assert_eq!(
            all.contains("[cluster.files] unknown variant `ftp`"),
            cfg!(feature = "cluster"),
            "{all}"
        );
    }

    #[test]
    fn the_environment_wins() {
        let env = Env {
            instance_id: Some("pod-1".into()),
            secret: Some("from-the-environment".into()),
            advertise: Some("10.1.2.3".into()),
        };
        let mut config = on(Some("from-config"));
        config.secret = None;
        config.internal.host = "0.0.0.0".into();
        let s = config.resolve(env, &shared(), true).unwrap().unwrap();
        assert_eq!(s.instance_id, "pod-1");
        assert_eq!(s.secret, b"from-the-environment");
        assert_eq!(s.advertise, "10.1.2.3");
    }

    #[test]
    fn every_problem_is_reported() {
        let stores = [
            used("[db.main] store", "sqlite", "sqlite"),
            used("[db.cluster] store", "pg", "postgres"),
            StoreUse {
                setting: "[director] queue_store",
                store: "nope".into(),
                backend: Err("unknown store \"nope\" (not in [stores])".into()),
            },
        ];
        let mut config = on(None);
        config.secret = None;
        config.internal.host = "0.0.0.0".into();
        config.lease_ttl = "2s".into();
        config.lease_renew_every = "1s".into();
        config.labels.insert("zone".into(), "a b".into());
        let problems = config.resolve(Env::default(), &stores, false).unwrap_err();
        let all = problems.join("\n");
        for expected in [
            "feature `cluster`",
            "no instance id",
            "no cluster secret",
            "[cluster] labels: \"zone\"",
            "lease_ttl: at least 3s",
            "advertise or FLWRS_CLUSTER_ADVERTISE",
            "[db.main] store \"sqlite\" is a SQLite store",
            "[db.cluster] store \"pg\" isn't [db.main]'s",
            "unknown store",
        ] {
            assert!(all.contains(expected), "{expected:?} in {problems:#?}");
        }
    }

    #[test]
    fn timings_and_secrets_are_checked() {
        let mut config = on(Some("a"));
        config.lease_renew_every = "6s".into();
        config.secret = Some("short".into());
        let problems = config.resolve(Env::default(), &shared(), true).unwrap_err();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].contains("16 bytes"), "{problems:?}");
        assert!(problems[1].contains("at most a third"), "{problems:?}");
    }

    #[test]
    fn ids_are_plain() {
        for good in ["a", "flwrs-0", "node_1.dc-2", &"x".repeat(MAX_ID_LEN)] {
            assert!(valid_id(good), "{good}");
        }
        for bad in ["", "a b", "a/b", "ü", &"x".repeat(MAX_ID_LEN + 1)] {
            assert!(!valid_id(bad), "{bad}");
        }
        let problems = on(Some("a b"))
            .resolve(Env::default(), &shared(), true)
            .unwrap_err();
        assert_eq!(problems.len(), 1);
        assert!(
            problems[0].starts_with("[cluster] instance_id \"a b\""),
            "{problems:?}"
        );
        let env = Env {
            instance_id: Some("ok".into()),
            ..Env::default()
        };
        assert!(on(Some("a b")).resolve(env, &shared(), true).is_ok());
    }
}
