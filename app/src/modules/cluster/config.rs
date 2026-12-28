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

/// This instance's labels from its deployment, `name=value,…`: over the
/// config's and the labels file's.
pub(crate) const LABELS_ENV: &str = "FLWRS_LABELS";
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
    /// A file of more labels, `name="value"` lines (as Kubernetes' downward
    /// API writes a pod's labels or annotations), over the config's and
    /// under `FLWRS_LABELS`; read again when it changes, so a relabelled
    /// pod's scenes are placed by its new labels. Lines that aren't valid
    /// labels are skipped with a warning; a missing file adds nothing.
    #[schema(value_type = Option<String>)]
    pub labels_file: Option<PathBuf>,
    /// What this instance takes only from scenes that tolerate it (their
    /// `placement` groups' `tolerations`): `[{key, value, effect}]`, effect
    /// `no_schedule` (nothing new placed here), `prefer_no_schedule` (only
    /// when nowhere else fits) or `no_execute` (also moves untolerating
    /// scenes off). The start value: the API and the Cluster page change
    /// them at run time.
    #[schema(value_type = Vec<Object>)]
    pub taints: Vec<flwrs_types::groups::Taint>,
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
    /// Whether this instance may be the assigner (the one that places the
    /// scenes): `allow`, `avoid` (only while no other instance can) or
    /// `never` (a cluster of only such instances places nothing).
    pub assigner: AssignerRole,
    /// The least share of this instance kept for the assigner's work while
    /// it's the assigner, 0–1 (1: it counts as full, so scenes go elsewhere
    /// while others have room). The work's measured CPU time counts anyway.
    pub assigner_reserve: f64,
    /// `[cluster.capacity]`: what this instance may use, for placing scenes
    /// by load. Unset values are detected.
    pub capacity: CapacityConfig,
    /// `[cluster.rebalance]`: moving running scenes to even the load out.
    /// Read by the assigner (set it alike on every instance).
    pub rebalance: RebalanceConfig,
    /// `[cluster.autoscale]`: cool scenes' replica counts following their
    /// nodes' backlogs. Read by the assigner (set it alike on every instance).
    pub autoscale: AutoscaleConfig,
}

/// `[cluster.autoscale]`: how cool scenes' nodes with a `replicas.max` above
/// their `min` scale. A node's backlog (the events waiting in its shared
/// queue) over its target per replica adds replicas at once (up to `max`);
/// one below it for `scale_down_after` removes one (down to `min`).
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct AutoscaleConfig {
    /// Events waiting per replica that a node aims at, for nodes (and
    /// scenes) that don't set `replicas.target_backlog`. At least 1.
    pub target_backlog: u64,
    /// How long a node's backlog must stay below what one replica fewer
    /// would handle before it loses one (and again before the next).
    pub scale_down_after: String,
}

impl Default for AutoscaleConfig {
    fn default() -> Self {
        Self {
            target_backlog: 100,
            scale_down_after: "5m".into(),
        }
    }
}

/// `[cluster.autoscale]`, checked.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AutoscaleSettings {
    pub target_backlog: u64,
    pub scale_down_after: Duration,
}

impl AutoscaleConfig {
    /// Checked, every problem reported.
    pub(crate) fn resolve(&self, problems: &mut Vec<String>) -> Option<AutoscaleSettings> {
        let before = problems.len();
        if self.target_backlog == 0 {
            problems.push("[cluster.autoscale] target_backlog: at least 1".into());
        }
        let down = match parse_duration(&self.scale_down_after) {
            Ok(d) if d >= Duration::from_secs(1) => Some(d),
            Ok(_) => {
                problems.push("[cluster.autoscale] scale_down_after: at least 1s".into());
                None
            }
            Err(e) => {
                problems.push(format!("[cluster.autoscale] scale_down_after: {e}"));
                None
            }
        };
        if problems.len() > before {
            return None;
        }
        Some(AutoscaleSettings {
            target_backlog: self.target_backlog,
            scale_down_after: down?,
        })
    }
}

/// `[cluster] assigner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AssignerRole {
    #[default]
    Allow,
    /// Only while no other instance can.
    Avoid,
    Never,
}

/// `[cluster.rebalance] mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RebalanceMode {
    /// Moves are made.
    #[default]
    Auto,
    /// Moves are only listed, for an operator.
    Suggest,
    /// Nothing moves to even the load out.
    Off,
}

/// `[cluster.rebalance]`: when running scenes move to even the load out.
/// A scene moves only when that loses nothing (or what it would lose can
/// be drained first, or its nodes allow lossy moves).
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RebalanceConfig {
    /// `auto` (moves are made), `suggest` (listed for an operator) or `off`.
    pub mode: RebalanceMode,
    /// The spread of the instances' loads (the most loaded one's share of
    /// its capacity minus the least loaded one's) above which scenes move:
    /// 0.2 = 20 percentage points.
    pub threshold: f64,
    /// How long the spread must stay above the threshold before a scene
    /// moves (a burst moves nothing). At least `1s`.
    pub sustain: String,
    /// A scene that got its instance more recently than this stays put.
    pub cooldown: String,
    /// Scenes moved per round (every `check_every`), 1–100.
    pub max_moves: u32,
}

impl Default for RebalanceConfig {
    fn default() -> Self {
        Self {
            mode: RebalanceMode::Auto,
            threshold: 0.2,
            sustain: "2m".into(),
            cooldown: "30m".into(),
            max_moves: 1,
        }
    }
}

/// `[cluster.rebalance]`, checked.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RebalanceSettings {
    pub mode: RebalanceMode,
    pub threshold: f64,
    pub sustain: Duration,
    pub cooldown: Duration,
    pub max_moves: u32,
}

impl RebalanceConfig {
    /// Checked, every problem reported.
    pub(crate) fn resolve(&self, problems: &mut Vec<String>) -> Option<RebalanceSettings> {
        let before = problems.len();
        if !(self.threshold.is_finite() && self.threshold > 0.0 && self.threshold <= 10.0) {
            problems
                .push("[cluster.rebalance] threshold: a number above 0 (and at most 10)".into());
        }
        if !(1..=100).contains(&self.max_moves) {
            problems.push("[cluster.rebalance] max_moves: 1–100".into());
        }
        let mut duration = |key: &str, text: &str| match parse_duration(text) {
            Ok(d) => Some(d),
            Err(e) => {
                problems.push(format!("[cluster.rebalance] {key}: {e}"));
                None
            }
        };
        let sustain = duration("sustain", &self.sustain);
        let cooldown = duration("cooldown", &self.cooldown);
        if problems.len() > before {
            return None;
        }
        Some(RebalanceSettings {
            mode: self.mode,
            threshold: self.threshold,
            sustain: sustain?,
            cooldown: cooldown?,
            max_moves: self.max_moves,
        })
    }
}

/// `[cluster.capacity]`. What isn't set is detected: the orchestrator's
/// requests and limits (`FLWRS_CPU_REQUEST_MILLICORES`,
/// `FLWRS_CPU_LIMIT_MILLICORES`, `FLWRS_MEMORY_REQUEST_BYTES`,
/// `FLWRS_MEMORY_LIMIT_BYTES`, e.g. from Kubernetes' downward API), then
/// cgroup quotas, then the machine.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CapacityConfig {
    /// Which figure counts where both are known: `request` (what's
    /// guaranteed) or `limit` (what it may burst to). Memory is never taken
    /// above the limit.
    pub basis: CapacityBasis,
    /// Cores this instance may use (fractions allowed).
    pub cores: Option<f64>,
    /// Memory this instance may use, in bytes.
    pub memory_bytes: Option<u64>,
    /// Events per second it can route, per core (when `events_per_second`
    /// isn't set).
    pub events_per_core: f64,
    /// Event bytes per second it can route, per core (when
    /// `bytes_per_second` isn't set).
    pub bytes_per_core: u64,
    /// Events per second it can route (instead of `events_per_core` × cores).
    pub events_per_second: Option<f64>,
    /// Event bytes per second it can route.
    pub bytes_per_second: Option<u64>,
    /// How many scenes count as full (unset: not counted). A measure, not a
    /// hard limit.
    pub max_scenes: Option<u64>,
    /// The same for its scenes' nodes, added up.
    pub max_nodes: Option<u64>,
}

#[derive(Deserialize, Serialize, Debug, Clone, Copy, Default, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CapacityBasis {
    #[default]
    Request,
    Limit,
}

impl Default for CapacityConfig {
    fn default() -> Self {
        Self {
            basis: CapacityBasis::Request,
            cores: None,
            memory_bytes: None,
            events_per_core: 20_000.0,
            bytes_per_core: 50 * 1024 * 1024,
            events_per_second: None,
            bytes_per_second: None,
            max_scenes: None,
            max_nodes: None,
        }
    }
}

impl CapacityConfig {
    /// Every value that can't be a capacity.
    pub(crate) fn problems(&self) -> Vec<String> {
        let mut problems = vec![];
        let positive = |v: f64| v.is_finite() && v > 0.0;
        if let Some(c) = self.cores
            && !positive(c)
        {
            problems.push("[cluster.capacity] cores: a number above 0".into());
        }
        if !positive(self.events_per_core) {
            problems.push("[cluster.capacity] events_per_core: a number above 0".into());
        }
        if let Some(e) = self.events_per_second
            && !positive(e)
        {
            problems.push("[cluster.capacity] events_per_second: a number above 0".into());
        }
        for (name, v) in [
            ("memory_bytes", self.memory_bytes),
            ("bytes_per_core", Some(self.bytes_per_core)),
            ("bytes_per_second", self.bytes_per_second),
            ("max_scenes", self.max_scenes),
            ("max_nodes", self.max_nodes),
        ] {
            if v == Some(0) {
                problems.push(format!("[cluster.capacity] {name}: above 0"));
            }
        }
        problems
    }
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            instance_id: None,
            secret: None,
            secret_file: None,
            labels: BTreeMap::new(),
            labels_file: None,
            taints: vec![],
            lease_ttl: "15s".into(),
            lease_renew_every: "5s".into(),
            check_every: "5s".into(),
            drain_timeout: "60s".into(),
            internal: InternalConfig::default(),
            files: None,
            remote_plugins: RemotePluginsConfig::default(),
            assigner: AssignerRole::Allow,
            assigner_reserve: 0.0,
            capacity: CapacityConfig::default(),
            rebalance: RebalanceConfig::default(),
            autoscale: AutoscaleConfig::default(),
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
    /// The config's labels (`[cluster] labels`).
    pub labels: BTreeMap<String, String>,
    /// `FLWRS_LABELS`', over the labels file's.
    pub env_labels: BTreeMap<String, String>,
    pub labels_file: Option<PathBuf>,
    pub taints: Vec<flwrs_types::groups::Taint>,
    pub lease_ttl: Duration,
    pub renew_every: Duration,
    pub check_every: Duration,
    /// How long a shutdown waits for its scenes to stop, and a drain-move
    /// for a scene's queues to empty (unless the scene sets its own).
    pub drain_timeout: Duration,
    /// Where the internal channel listens.
    pub internal: SocketAddr,
    /// The host others reach this instance at.
    pub advertise: String,
    /// The shared files.
    pub files: FilesSettings,
    /// `[cluster.remote_plugins]` (its host checked not to be blank).
    pub remote_plugins: RemotePluginsConfig,
    pub assigner: AssignerRole,
    /// 0–1.
    pub assigner_reserve: f64,
    /// `[cluster.capacity]`, checked.
    pub capacity: CapacityConfig,
    /// `[cluster.rebalance]`, checked.
    pub rebalance: RebalanceSettings,
    /// `[cluster.autoscale]`, checked.
    pub autoscale: AutoscaleSettings,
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
    pub labels: Option<String>,
}

impl Env {
    pub(crate) fn read() -> Self {
        let var = |name| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        Self {
            instance_id: var(INSTANCE_ID_ENV),
            secret: var(SECRET_ENV),
            advertise: var(ADVERTISE_ENV),
            labels: var(LABELS_ENV),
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
        problems.extend(self.capacity.problems());
        if !(0.0..=1.0).contains(&self.assigner_reserve) {
            problems.push("[cluster] assigner_reserve: a share from 0 to 1".into());
        }
        let rebalance = self.rebalance.resolve(&mut problems);
        let autoscale = self.autoscale.resolve(&mut problems);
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
        let env_labels = match env.labels.as_deref().map(parse_label_list) {
            None => BTreeMap::new(),
            Some(Ok(labels)) => labels,
            Some(Err(e)) => {
                problems.push(format!("{LABELS_ENV}: {e}"));
                BTreeMap::new()
            }
        };
        problems.extend(taint_problems(&self.taints, "[cluster] taints"));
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
                Ok("nats" | "kafka") if used.setting.starts_with("[db.") => problems.push(format!(
                    "{} \"{}\" is a message broker: a database needs Postgres or MySQL / MariaDB",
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
            Some(rebalance),
            Some(autoscale),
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
            rebalance,
            autoscale,
        )
        else {
            unreachable!("a part that didn't resolve reported a problem");
        };
        Ok(Some(ClusterSettings {
            instance_id,
            secret,
            labels: self.labels,
            env_labels,
            labels_file: self.labels_file,
            taints: self.taints,
            lease_ttl,
            renew_every,
            check_every,
            drain_timeout,
            internal,
            advertise,
            files,
            remote_plugins,
            assigner: self.assigner,
            assigner_reserve: self.assigner_reserve,
            capacity: self.capacity,
            rebalance,
            autoscale,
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

/// What's wrong with a list of taints (the config's, or set through the
/// API): keys as label names, values as label values, one taint per key and
/// effect, at most 32.
pub(crate) fn taint_problems(taints: &[flwrs_types::groups::Taint], from: &str) -> Vec<String> {
    let mut problems = vec![];
    let mut seen = std::collections::BTreeSet::new();
    for t in taints {
        if t.key.is_empty()
            || !valid_label(&t.key, true)
            || t.value.as_ref().is_some_and(|v| !valid_label(v, false))
        {
            problems.push(format!(
                "{from}: {}: keys are 1–63 letters, digits, '.', '_', '-' and '/'; values up to 63 letters, digits, '.', '_' and '-'",
                t.describe()
            ));
        }
        if !seen.insert((t.key.as_str(), t.effect)) {
            problems.push(format!(
                "{from}: {} is there twice (one taint per key and effect)",
                t.describe()
            ));
        }
    }
    if taints.len() > 32 {
        problems.push(format!("{from}: at most 32"));
    }
    problems
}

impl ClusterSettings {
    /// This instance's labels: the config's, then the file's (`file`, as
    /// last read), then `FLWRS_LABELS`', each over the one before.
    pub(crate) fn merged_labels(
        &self,
        file: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        let mut out = self.labels.clone();
        out.extend(file.iter().map(|(k, v)| (k.clone(), v.clone())));
        out.extend(self.env_labels.iter().map(|(k, v)| (k.clone(), v.clone())));
        out
    }
}

/// `name=value,…` (`FLWRS_LABELS`): every label valid, else what's wrong.
pub(crate) fn parse_label_list(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (name, value) = part
            .split_once('=')
            .ok_or_else(|| format!("\"{part}\" isn't name=value"))?;
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() || !valid_label(name, true) || !valid_label(value, false) {
            return Err(format!(
                "\"{name}\" = \"{value}\": names are 1–63 letters, digits, '.', '_', '-' and '/'; values up to 63 letters, digits, '.', '_' and '-'"
            ));
        }
        out.insert(name.to_string(), value.to_string());
    }
    Ok(out)
}

#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "cluster mode reads it")
)]
/// A labels file's `name="value"` lines (the value quoted as Kubernetes
/// writes it; unquoted taken as it is) → the labels, and a warning per
/// line skipped (not a label: e.g. an annotation's long value).
pub(crate) fn parse_labels_file(text: &str) -> (BTreeMap<String, String>, Vec<String>) {
    let mut out = BTreeMap::new();
    let mut skipped = vec![];
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Some((name, value)) = line.split_once('=') else {
            skipped.push(format!("\"{line}\" isn't name=\"value\""));
            continue;
        };
        let (name, value) = (name.trim(), value.trim());
        let value = if value.starts_with('"') {
            match serde_json::from_str::<String>(value) {
                Ok(v) => v,
                Err(_) => {
                    skipped.push(format!("{name}: its value isn't quoted text"));
                    continue;
                }
            }
        } else {
            value.to_string()
        };
        if name.is_empty() || !valid_label(name, true) || !valid_label(&value, false) {
            skipped.push(format!("{name}: not a label (names and values up to 63 letters, digits, '.', '_', '-'; names also '/')"));
            continue;
        }
        out.insert(name.to_string(), value);
    }
    (out, skipped)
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
            labels: Some("zone=b, rack=r2".into()),
        };
        let mut config = on(Some("from-config"));
        config.secret = None;
        config.internal.host = "0.0.0.0".into();
        let s = config.resolve(env, &shared(), true).unwrap().unwrap();
        assert_eq!(s.instance_id, "pod-1");
        assert_eq!(s.secret, b"from-the-environment");
        assert_eq!(s.advertise, "10.1.2.3");
    }

    /// Labels: the config's, then the file's, then `FLWRS_LABELS`'.
    #[test]
    fn labels_come_from_the_config_a_file_and_the_environment() {
        let mut config = on(Some("a"));
        config.labels.insert("zone".into(), "a".into());
        config.labels.insert("tier".into(), "gold".into());
        config.labels.insert("rack".into(), "r0".into());
        let env = Env {
            labels: Some("zone=c".into()),
            ..Env::default()
        };
        let s = config.resolve(env, &shared(), true).unwrap().unwrap();
        let (file, skipped) = parse_labels_file(concat!(
            "rack=\"r1\"\n",
            "zone=\"b\"\n",
            "app.kubernetes.io/name=\"flwrs\"\n",
            "kubernetes.io/config.seen=\"2026-12-27T10:00:00.000Z\"\n",
            "\n",
            "nonsense\n",
        ));
        assert_eq!(skipped.len(), 2, "{skipped:?}");
        let merged = s.merged_labels(&file);
        let get = |k: &str| merged.get(k).map(String::as_str);
        assert_eq!(get("tier"), Some("gold"), "the config's");
        assert_eq!(get("rack"), Some("r1"), "the file over the config");
        assert_eq!(get("zone"), Some("c"), "the environment over both");
        assert_eq!(get("app.kubernetes.io/name"), Some("flwrs"));

        let env = Env {
            labels: Some("zone=a b".into()),
            ..Env::default()
        };
        let problems = on(Some("a")).resolve(env, &shared(), true).unwrap_err();
        assert!(
            problems.iter().any(|p| p.starts_with(LABELS_ENV)),
            "{problems:?}"
        );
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
            used("[director] spill_queue_store", "files", "sqlite"),
            used("[director] durable_queue_store", "kafka", "kafka"),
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
            "[director] spill_queue_store \"files\" is a SQLite store",
        ] {
            assert!(all.contains(expected), "{expected:?} in {problems:#?}");
        }
        assert!(
            !all.contains("durable_queue_store"),
            "a broker holds durable queues"
        );
    }

    #[test]
    fn a_database_is_never_a_broker() {
        let stores = [
            used("[db.main] store", "nats", "nats"),
            used("[db.cluster] store", "nats", "nats"),
            used("[director] cool_queue_store", "nats", "nats"),
        ];
        let problems = on(Some("a"))
            .resolve(Env::default(), &stores, true)
            .unwrap_err();
        let all = problems.join("\n");
        assert!(
            all.contains("[db.main] store \"nats\" is a message broker"),
            "{all}"
        );
        assert!(
            all.contains("[db.cluster] store \"nats\" is a message broker"),
            "{all}"
        );
        assert!(!all.contains("cool_queue_store"), "{all}");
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
    fn capacity_values_are_checked() {
        let mut config = on(Some("a"));
        config.capacity.cores = Some(0.0);
        config.capacity.events_per_core = f64::NAN;
        config.capacity.max_nodes = Some(0);
        let problems = config.resolve(Env::default(), &shared(), true).unwrap_err();
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(problems.iter().all(|p| p.starts_with("[cluster.capacity]")));
        let config: ClusterConfig =
            toml::from_str("[capacity]\nbasis = \"limit\"\ncores = 1.5\n").unwrap();
        assert_eq!(config.capacity.basis, CapacityBasis::Limit);
        assert_eq!(config.capacity.cores, Some(1.5));
    }

    #[test]
    fn autoscale_values_are_checked() {
        let mut problems = vec![];
        let settings = AutoscaleConfig::default().resolve(&mut problems).unwrap();
        assert_eq!(settings.target_backlog, 100);
        assert_eq!(settings.scale_down_after, Duration::from_secs(300));
        let bad = AutoscaleConfig {
            target_backlog: 0,
            scale_down_after: "0s".into(),
        };
        assert!(bad.resolve(&mut problems).is_none());
        assert_eq!(problems.len(), 2, "{problems:?}");
        let config: ClusterConfig =
            toml::from_str("[autoscale]\ntarget_backlog = 20\nscale_down_after = \"1m\"\n")
                .unwrap();
        assert_eq!(config.autoscale.target_backlog, 20);
    }

    #[test]
    fn rebalance_values_are_checked() {
        let settings = on(Some("a"))
            .resolve(Env::default(), &shared(), true)
            .unwrap()
            .unwrap();
        assert_eq!(
            settings.rebalance,
            RebalanceSettings {
                mode: RebalanceMode::Auto,
                threshold: 0.2,
                sustain: Duration::from_secs(120),
                cooldown: Duration::from_secs(1800),
                max_moves: 1,
            }
        );
        let mut config = on(Some("a"));
        config.rebalance.threshold = 0.0;
        config.rebalance.max_moves = 0;
        config.rebalance.sustain = "soon".into();
        config.rebalance.cooldown = "1x".into();
        let problems = config.resolve(Env::default(), &shared(), true).unwrap_err();
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(
            problems
                .iter()
                .all(|p| p.starts_with("[cluster.rebalance]"))
        );
        let config: ClusterConfig =
            toml::from_str("[rebalance]\nmode = \"suggest\"\nmax_moves = 3\n").unwrap();
        assert_eq!(config.rebalance.mode, RebalanceMode::Suggest);
        assert_eq!(config.rebalance.max_moves, 3);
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
