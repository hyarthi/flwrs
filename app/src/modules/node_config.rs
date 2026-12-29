//! A scene node's `config` JSON: how the hub launches and supervises the
//! plugin instance. Shared by the scene service (validation), the plugin
//! registry (manifest `runtime_defaults`) and, later, the director.

use crate::modules::duration::parse_duration;
use crate::modules::plugin::manifest::{self, LaunchSpec};
use crate::modules::plugin::node_rules::NodeRules;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// Plugins back off up to this long between reconnect attempts (protocol rule),
/// so the hub's reconnect timeout must be longer.
pub(crate) const PLUGIN_MAX_RECONNECT_BACKOFF_MS: u64 =
    flwrs_plugin::plugin::core::MAX_RECONNECT_DELAY.as_millis() as u64;
/// Minimum length of a remote node's pre-shared token.
pub(crate) const MIN_TOKEN_LEN: usize = 16;
/// Maximum length of a remote node's `remote_id`.
pub(crate) const MAX_REMOTE_ID_LEN: usize = 128;

#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LaunchMode {
    /// The hub starts the plugin as a child process.
    #[default]
    Local,
    /// The plugin runs elsewhere and connects with a pre-shared token.
    Remote,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct NodeConfig {
    #[serde(default)]
    pub launch: LaunchMode,
    #[serde(default, skip_serializing_if = "RuntimeConfig::is_empty")]
    pub runtime: RuntimeConfig,
    /// The scene groups this node is in, by id. Changing it alone doesn't
    /// restart the node (a change to the threads it then gets does).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// Saved injects: events sent into the running scene as if this node
    /// emitted them, one-off or on a schedule (`crate::modules::inject`).
    /// Sources and transforms only. Changing them alone doesn't restart the
    /// node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inject: Vec<crate::modules::inject::Preset>,
    /// Pre-shared token (remote nodes only). Write-only in the API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Remote nodes only: the id the remote plugin is started with (`--id`)
    /// and sends in `Initialize`. Unlike the node id it survives export and
    /// import, so a remote plugin keeps working after its scene moves to
    /// another server. Not unique: the token tells nodes with the same
    /// `remote_id` apart. Defaults to the node id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_id: Option<String>,
    /// Free-form launch arguments, shaped by the plugin's manifest (local nodes only).
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub launch_args: Value,
    /// Remote nodes only: `token` (pre-shared, the default) or `mtls` (a
    /// client certificate). Unset = the scene's `defaults.remote_auth`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<RemoteAuth>,
    /// Remote nodes with `token` auth only: whether they must connect to the
    /// TLS listener. Unset = the scene's default, else true when the hub has
    /// a TLS listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_tls: Option<bool>,
    /// Remote nodes with `mtls` auth only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<NodeTls>,
    /// Remote nodes only: the endpoint of the plugin's configurator on the
    /// remote side (`docs/plugin-spec.md` §4.1). Without it, a remote node
    /// sets its plugin's configured fields itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configurator: Option<RemoteConfigurator>,
    /// A partitioned scene's source or transform: the key its new traces'
    /// slots come from, and where it runs (`crate::modules::slots`).
    /// Changing it alone doesn't restart the node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition: Option<crate::modules::slots::NodePartition>,
    /// A cool scene's node: how many replicas run (else the scene's
    /// `defaults.replicas`, else one). Changing it alone doesn't restart the
    /// node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<crate::modules::cool::Replicas>,
    /// A cool scene's node: how its replicas share its input (`shared`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<crate::modules::cool::Delivery>,
}

/// A remote node's configurator endpoint: the configurator contract, as a
/// JSON POST.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoteConfigurator {
    /// `https://…`, or `http://…` on a trusted network only. Must be within
    /// `[plugins] remote_configurator_urls`.
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<ConfiguratorAuth>,
    /// The node's uploaded PEM file with the CA(s) of the endpoint's
    /// certificate. Default: the bundled Mozilla roots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca: Option<String>,
    /// Also send the node's secret launch args (default: left out).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub send_secrets: bool,
}

/// How the server authenticates to a remote configurator. Passwords and
/// tokens are write-only, like the node's token.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ConfiguratorAuth {
    Basic {
        username: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },
    Bearer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    /// The node's uploads: a client certificate (chain) and its key (PEM).
    Mtls { cert: String, key: String },
}

impl RemoteConfigurator {
    /// The secrets (basic password, bearer token) left out, for the API and exports.
    pub(crate) fn without_secrets(&self) -> Self {
        let mut copy = self.clone();
        match &mut copy.auth {
            Some(ConfiguratorAuth::Basic { password, .. }) => *password = None,
            Some(ConfiguratorAuth::Bearer { token }) => *token = None,
            _ => {}
        }
        copy
    }

    /// Fills in the secrets an update left out from the stored ones (same
    /// auth type and user).
    pub(crate) fn keep_secrets(&mut self, stored: &Self) {
        match (&mut self.auth, &stored.auth) {
            (
                Some(ConfiguratorAuth::Basic {
                    username,
                    password: p @ None,
                }),
                Some(ConfiguratorAuth::Basic {
                    username: u,
                    password: Some(old),
                }),
            ) if username == u => *p = Some(old.clone()),
            (
                Some(ConfiguratorAuth::Bearer { token: t @ None }),
                Some(ConfiguratorAuth::Bearer { token: Some(old) }),
            ) => *t = Some(old.clone()),
            _ => {}
        }
    }

    /// Whether a change of this block calls for running the configurator
    /// again: the endpoint or what it's sent, not the credentials.
    pub(crate) fn same_target(&self, other: &Self) -> bool {
        self.url == other.url && self.send_secrets == other.send_secrets
    }

    /// The uploads it names (CA, client certificate and key).
    pub(crate) fn uploads(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.ca.iter().map(String::as_str).collect();
        if let Some(ConfiguratorAuth::Mtls { cert, key }) = &self.auth {
            names.push(cert);
            names.push(key);
        }
        names
    }

    fn validate(&self) -> Vec<String> {
        let mut errors = vec![];
        let lower = self.url.to_ascii_lowercase();
        let rest = lower
            .strip_prefix("https://")
            .or_else(|| lower.strip_prefix("http://"));
        match rest {
            Some(rest) if !rest.split(['/', '?', '#']).next().unwrap_or_default().is_empty() && !rest.contains('@') => {}
            _ => errors.push(format!(
                "config.configurator.url {:?} must be an http:// or https:// URL with a host (and no credentials in it)",
                self.url
            )),
        }
        match &self.auth {
            Some(ConfiguratorAuth::Basic { username, .. }) if username.is_empty() => {
                errors.push("config.configurator.auth.username can't be empty".into())
            }
            Some(ConfiguratorAuth::Mtls { cert, key }) if cert.is_empty() || key.is_empty() => {
                errors.push(
                    "config.configurator.auth: mtls needs cert and key (the node's uploads)".into(),
                )
            }
            Some(ConfiguratorAuth::Mtls { .. }) if !lower.starts_with("https://") => {
                errors.push("config.configurator.auth: mtls needs an https:// url".into())
            }
            _ => {}
        }
        if self.ca.is_some() && !lower.starts_with("https://") {
            errors.push("config.configurator.ca needs an https:// url".into());
        }
        errors
    }

    /// The missing secret, if the auth needs one.
    pub(crate) fn missing_secret(&self) -> Option<String> {
        match &self.auth {
            Some(ConfiguratorAuth::Basic { password: None, .. }) => {
                Some("config.configurator.auth.password is required for basic auth".into())
            }
            Some(ConfiguratorAuth::Bearer { token: None }) => {
                Some("config.configurator.auth.token is required for bearer auth".into())
            }
            _ => None,
        }
    }
}

/// A remote node's client-certificate settings.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct NodeTls {
    /// Pins the plugin's certificate: its SHA-256 fingerprint (hex, colons
    /// allowed). Unset = the certificate must chain to `[hub.tls] client_ca`
    /// and name the node's `remote_id` (SAN or CN).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert_sha256: Option<String>,
}

/// How the hub checks a remote node's plugin, all defaults applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EffectiveAuth {
    Token {
        require_tls: bool,
    },
    /// `pin`: a normalised (lower-case hex, no colons) SHA-256 fingerprint.
    Mtls {
        pin: Option<String>,
    },
}

/// A SHA-256 fingerprint in hex (colons and case ignored), normalised.
pub(crate) fn normalize_fingerprint(pin: &str) -> Option<String> {
    let hex: String = pin
        .chars()
        .filter(|c| *c != ':')
        .collect::<String>()
        .to_ascii_lowercase();
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hex)
}

#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuntimeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconnect_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_delay_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_backoff: Option<BackoffConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kill_grace_ms: Option<u64>,
    /// Consecutive failed launches to retry before the node fails: 0 = fail
    /// on the first, -1 = try forever. `None`: the plugin's default, else 5
    /// until a critical node or one a reload started first runs, and no
    /// limit otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_restarts: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutdown_grace_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryConfig>,
    /// Cores the plugin may use (1 = single-threaded; 0 = the plugin
    /// decides), delivered as its manifest's `threads` says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<u32>,
    /// Whether the scene fails with this node. A critical node that fails
    /// stops the scene; any other is taken offline and the scene runs on.
    /// `None`: the plugin's default, else not critical. Changing it doesn't
    /// restart the node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_critical_path: Option<bool>,
    /// Whether automatic rebalancing may move the node's scene when a move
    /// loses what the node keeps in its folder. `None`: the scene's
    /// `defaults.allow_lossy_moves`, else no. Failover and drains move it
    /// regardless. Changing it doesn't restart the node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_lossy_moves: Option<bool>,
    /// Producers with `CREDITS`: events the plugin may have sent that the
    /// hub hasn't finished routing. `None`: `[hub] credit_window`. Changing
    /// it reconnects the plugin (no restart).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_window: Option<u32>,
    /// Producers with `CREDIT_BYTES`: body bytes it may have sent that the
    /// hub hasn't finished routing (never below the event size limit).
    /// `None`: `[hub] credit_bytes`. Reconnects the plugin when changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_bytes: Option<u64>,
    /// Consumers with `ACKS`: body bytes the hub may have sent and the
    /// plugin not acked yet (one event may go past it); lowers what the
    /// plugin asks for. `None`: what the plugin asks for, within `[hub]
    /// max_unacked_bytes`. Reconnects the plugin when changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_unacked_bytes: Option<u64>,
    /// Cluster mode: what the node needs of its instance; a scene goes only
    /// where its nodes' requests fit what's left of the instance's
    /// capacity. `None`: the plugin's default, else nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests: Option<Requests>,
    /// Sinks and transforms: events whose idempotency key the node was given
    /// already are dropped before its queue. `None`: off. Changing it
    /// doesn't restart the node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup: Option<DedupConfig>,
}

/// Most keys a node's dedup keeps, unless it says otherwise.
pub(crate) const DEFAULT_DEDUP_KEYS: u64 = 100_000;
const MAX_DEDUP_KEYS: u64 = 10_000_000;
const DEFAULT_DEDUP_WINDOW: Duration = Duration::from_secs(3600);
const MAX_DEDUP_WINDOW: Duration = Duration::from_secs(30 * 86_400);

/// `runtime.dedup`: one of `key`, `template` and `lua`, read from the event
/// as the node receives it.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct DedupConfig {
    /// Dot paths. An event with none of these fields isn't checked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key: Vec<String>,
    /// A template (Jinja syntax) whose text is the key; empty: not checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// The body of `function(payload, meta)` returning the key; `nil` or an
    /// empty text: not checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lua: Option<String>,
    /// How long a key is remembered from when it was first seen (`1h`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    /// Keys remembered at most (100 000); the oldest go first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_keys: Option<u64>,
    /// Keep the keys in the node's queue store too, so they outlast a
    /// restart or a move. Default: memory only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub store: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl DedupConfig {
    /// Its key as a partition key (the same forms and rules).
    pub(crate) fn as_partition(&self) -> crate::modules::slots::NodePartition {
        crate::modules::slots::NodePartition {
            key: self.key.clone(),
            template: self.template.clone(),
            lua: self.lua.clone(),
            ..Default::default()
        }
    }

    /// Both read the same key from an event.
    pub(crate) fn same_key(&self, other: &Self) -> bool {
        self.as_partition() == other.as_partition()
    }

    pub(crate) fn window(&self) -> Duration {
        self.window
            .as_deref()
            .and_then(|w| parse_duration(w).ok())
            .unwrap_or(DEFAULT_DEDUP_WINDOW)
    }

    pub(crate) fn max_keys(&self) -> usize {
        usize::try_from(self.max_keys.unwrap_or(DEFAULT_DEDUP_KEYS)).unwrap_or(usize::MAX)
    }

    fn validate(&self, prefix: &str) -> Vec<String> {
        let mut errors: Vec<String> = self
            .as_partition()
            .validate()
            .into_iter()
            .map(|p| {
                p.replacen("config.partition", &format!("{prefix}.dedup"), 1)
                    .replace("key, constant, template and lua", "key, template and lua")
            })
            .collect();
        if self.key.is_empty() && self.template.is_none() && self.lua.is_none() {
            errors.push(format!(
                "{prefix}.dedup: needs a key: one of key, template and lua"
            ));
        }
        match self.window.as_deref().map(parse_duration) {
            Some(Err(e)) => errors.push(format!("{prefix}.dedup.window: {e}")),
            Some(Ok(d)) if d < Duration::from_secs(1) || d > MAX_DEDUP_WINDOW => {
                errors.push(format!("{prefix}.dedup.window: between 1s and 30d"))
            }
            _ => {}
        }
        if self
            .max_keys
            .is_some_and(|n| !(1..=MAX_DEDUP_KEYS).contains(&n))
        {
            errors.push(format!("{prefix}.dedup.max_keys: 1 to {MAX_DEDUP_KEYS}"));
        }
        errors
    }
}

/// What a node needs of the instance running it (`runtime.requests`).
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Requests {
    /// Cores (fractions allowed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
}

/// Redelivery of events to a plugin that acknowledges them (capability ACKS).
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeliveryConfig {
    /// Deliveries of one event (the first included) before it's dead-lettered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u64>,
    /// Wait before redelivering an event the plugin rejected with retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_delay_ms: Option<u64>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct BackoffConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiplier: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_delay_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_after_ms: Option<u64>,
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WhenFull {
    Block,
    DropNewest,
    DropOldest,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueueConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_event_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_full: Option<WhenFull>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_timeout_ms: Option<u64>,
    /// `drop_oldest` only: the most queued events one incoming event may
    /// evict. If fitting it would take more, nothing is evicted and the
    /// incoming event is dropped instead. `None` = no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_evictions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spill: Option<SpillConfig>,
    /// Keep queued events on disk until the plugin acknowledges them, across
    /// hub restarts. `None` = the scene's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub durable: Option<bool>,
    /// The store (`[stores.<name>]`) the node's queue keeps its events in,
    /// whatever its kind, unless a store for its kind is set (below, the
    /// scene's or the server's). `None` = the scene's `defaults.queue_store`,
    /// else `[director] queue_store`. A deployment choice: manifests'
    /// `runtime_defaults` can't set it (nor the three below).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    /// The store of a spill queue (a database or file store, never a
    /// message broker).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spill_store: Option<String>,
    /// The store of a durable queue in a hot scene.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub durable_store: Option<String>,
    /// The store of a cool scene's shared queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cool_store: Option<String>,
}

impl QueueConfig {
    /// The stores the node names.
    pub(crate) fn store_picks(&self) -> crate::modules::director::queue::picks::StorePicks {
        crate::modules::director::queue::picks::StorePicks {
            any: self.store.clone(),
            spill: self.spill_store.clone(),
            durable: self.durable_store.clone(),
            cool: self.cool_store.clone(),
        }
    }
}

#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpillConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max_events: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_max_events: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refill_watermark: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_batch: Option<u64>,
    /// Rows on disk listed in memory (seq and size), for refills and
    /// `drop_oldest`; the rest are only counted, and listed as needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_max_events: Option<u64>,
}

/// How a remote node's plugin authenticates.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RemoteAuth {
    /// The node's pre-shared token (`config.token`).
    Token,
    /// A client certificate on the TLS listener.
    Mtls,
}

/// Defaults a scene sets for its nodes (`scenes.defaults`). Every key is
/// optional, and a node's own setting wins.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SceneDefaults {
    /// Keep queued events on disk until acknowledged (`runtime.queue.durable`).
    /// Default: false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub durable: Option<bool>,
    /// The store node queues keep their events in, whatever their kind,
    /// unless a store for their kind is set (`runtime.queue.store`).
    /// Default: `[director] queue_store`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_store: Option<String>,
    /// The store spill queues keep their events in (a database or file
    /// store; `runtime.queue.spill_store`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spill_queue_store: Option<String>,
    /// The store durable queues keep their events in, in a hot scene
    /// (`runtime.queue.durable_store`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub durable_queue_store: Option<String>,
    /// The store a cool scene's shared queues keep their events in
    /// (`runtime.queue.cool_store`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cool_queue_store: Option<String>,
    /// How remote nodes authenticate (a node's `auth`). Default: `token`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_auth: Option<RemoteAuth>,
    /// Whether remote nodes using a token must connect over TLS (a node's
    /// `require_tls`). Default: true when the hub has a TLS listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_tls: Option<bool>,
    /// How long this scene waits out retryable pre-flight problems; what's
    /// left out comes from `[director] preflight_retry`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_retry: Option<PreflightRetryOverride>,
    /// Whether automatic rebalancing may move the scene when a move loses
    /// what nodes keep in their folders (a node's
    /// `runtime.allow_lossy_moves`). Default: false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_lossy_moves: Option<bool>,
    /// Cluster mode: how long a drain-move may wait for the scene's memory
    /// and spill queues to empty before it moves on, losing what's left
    /// (`30s`, `5m`). Default: `[cluster] drain_timeout`; at a shutdown,
    /// never past what's left of that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_timeout: Option<String>,
    /// Cluster mode: names other scenes' `placement` groups refer to
    /// (`apart_from`, `with`, `spread.among`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Cluster mode: how the scene runs: `hot` (whole on its hosts, each
    /// running every node for its slots) or `cool` (each node on its own,
    /// as replicas sharing its queue). Default: `hot`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<crate::modules::slots::SceneMode>,
    /// Cluster mode: the scene's events hashed into slots spread over
    /// several hosts. None: one slot, one host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partitioning: Option<crate::modules::slots::Partitioning>,
    /// A cool scene: its nodes' replicas unless they say (one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<crate::modules::cool::Replicas>,
    /// Events over the size limit (the hub's, a node's, a queue store's)
    /// travel as blobs (to plugins with capability `BLOB_REF`) instead of
    /// being refused. Unset: `[blobs] fallback`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_fallback: Option<bool>,
    /// The share of the scene's traces recorded for distributed tracing (0
    /// to 1), where the server traces. Default: `[telemetry.traces]
    /// sample_rate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_sample_rate: Option<f64>,
}

/// Why a scene tag isn't one: 1–64 lowercase letters, digits, `_` and `-`,
/// starting with a letter.
pub(crate) fn tag_problem(tag: &str) -> Option<String> {
    let mut chars = tag.chars();
    let ok = tag.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    (!ok).then(|| {
        format!("tag {tag:?}: use 1–64 lowercase letters, digits, _ and -, starting with a letter")
    })
}

/// A scene's `drain_timeout` at most this long.
const MAX_DRAIN_TIMEOUT: Duration = Duration::from_secs(24 * 3600);

impl SceneDefaults {
    /// The stores the scene names for its nodes' queues.
    pub(crate) fn store_picks(&self) -> crate::modules::director::queue::picks::StorePicks {
        crate::modules::director::queue::picks::StorePicks {
            any: self.queue_store.clone(),
            spill: self.spill_queue_store.clone(),
            durable: self.durable_queue_store.clone(),
            cool: self.cool_queue_store.clone(),
        }
    }

    /// The scene's own drain-move timeout, if it sets a valid one.
    pub(crate) fn is_cool(&self) -> bool {
        self.mode == Some(crate::modules::slots::SceneMode::Cool)
    }

    pub(crate) fn drain_timeout(&self) -> Option<Duration> {
        parse_duration(self.drain_timeout.as_deref()?).ok()
    }

    pub(crate) fn parse(json: &str) -> Result<Self, String> {
        serde_json::from_str(json).map_err(|e| format!("defaults: {e}"))
    }

    /// Range checks of what the scene sets itself.
    pub(crate) fn validate(&self) -> Vec<String> {
        let mut problems: Vec<String> = self
            .preflight_retry
            .as_ref()
            .map(|o| {
                o.validate()
                    .into_iter()
                    .map(|e| format!("defaults.preflight_retry.{e}"))
                    .collect()
            })
            .unwrap_or_default();
        for (key, store) in [
            ("queue_store", &self.queue_store),
            ("spill_queue_store", &self.spill_queue_store),
            ("durable_queue_store", &self.durable_queue_store),
            ("cool_queue_store", &self.cool_queue_store),
        ] {
            if let Some(store) = store
                && !store_name_valid(store)
            {
                problems.push(format!(
                    "defaults.{key}: a store name is letters, digits, '_' and '-'"
                ));
            }
        }
        for tag in &self.tags {
            problems.extend(tag_problem(tag).map(|e| format!("defaults.tags: {e}")));
        }
        if self.tags.len() > 32 {
            problems.push("defaults.tags: at most 32".into());
        }
        if let Some(rate) = self.trace_sample_rate
            && !(0.0..=1.0).contains(&rate)
        {
            problems.push("defaults.trace_sample_rate: must be from 0 to 1".into());
        }
        if let Some(p) = &self.partitioning {
            problems.extend(p.validate());
        }
        if let Some(r) = &self.replicas {
            problems.extend(r.validate("defaults.replicas"));
        }
        if self.is_cool() && self.partitioning.is_some() {
            problems.push(
                "defaults.partitioning: a cool scene has none (its nodes' replicas share their queues)"
                    .into(),
            );
        }
        if let Some(text) = &self.drain_timeout {
            match parse_duration(text) {
                Ok(d) if d < Duration::from_secs(1) || d > MAX_DRAIN_TIMEOUT => {
                    problems.push("defaults.drain_timeout: between 1s and 1d".into())
                }
                Ok(_) => {}
                Err(e) => problems.push(format!("defaults.drain_timeout: {e}")),
            }
        }
        problems
    }
}

/// Upper bound for `preflight_retry.max_attempts`.
pub(crate) const MAX_PREFLIGHT_ATTEMPTS: u32 = 10_000;

/// `[director] preflight_retry`: how a scene waits out retryable pre-flight
/// problems. It gives up at whichever limit comes first.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PreflightRetryConfig {
    /// Checks before giving up, the first one included (1 to 10000).
    pub max_attempts: u32,
    /// How long to keep trying, e.g. `5m` (units: s, m, h, d, w).
    pub max_wait: String,
    /// The wait before the second check; it doubles after each one.
    pub initial_delay: String,
    /// The longest wait between two checks.
    pub max_delay: String,
}

impl Default for PreflightRetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 10,
            max_wait: "5m".into(),
            initial_delay: "1s".into(),
            max_delay: "30s".into(),
        }
    }
}

/// A scene's own `preflight_retry`: each key optional.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreflightRetryOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wait: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_delay: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_delay: Option<String>,
}

impl PreflightRetryOverride {
    fn validate(&self) -> Vec<String> {
        let mut errors = vec![];
        if let Some(n) = self.max_attempts {
            errors.extend(check_attempts(n));
        }
        let mut parsed = |name: &str, text: &Option<String>| match text.as_deref() {
            None => None,
            Some(t) => match parse_duration(t) {
                Ok(d) => Some(d),
                Err(e) => {
                    errors.push(format!("{name}: {e}"));
                    None
                }
            },
        };
        parsed("max_wait", &self.max_wait);
        let initial = parsed("initial_delay", &self.initial_delay);
        let max = parsed("max_delay", &self.max_delay);
        if let (Some(initial), Some(max)) = (initial, max)
            && initial > max
        {
            errors.push("initial_delay: longer than max_delay".into());
        }
        errors
    }
}

fn check_attempts(n: u32) -> Option<String> {
    (!(1..=MAX_PREFLIGHT_ATTEMPTS).contains(&n))
        .then(|| format!("max_attempts must be between 1 and {MAX_PREFLIGHT_ATTEMPTS}"))
}

/// The limits in effect for a scene.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PreflightRetry {
    pub max_attempts: u32,
    pub max_wait: Duration,
    pub initial_delay: Duration,
    pub max_delay: Duration,
}

impl PreflightRetryConfig {
    /// Checks the settings and parses their durations.
    pub(crate) fn resolve(&self) -> Result<PreflightRetry, Vec<String>> {
        let mut errors: Vec<String> = check_attempts(self.max_attempts).into_iter().collect();
        let mut parsed = |name: &str, text: &str| {
            parse_duration(text).unwrap_or_else(|e| {
                errors.push(format!("{name}: {e}"));
                Duration::ZERO
            })
        };
        let max_wait = parsed("max_wait", &self.max_wait);
        let initial_delay = parsed("initial_delay", &self.initial_delay);
        let max_delay = parsed("max_delay", &self.max_delay);
        if initial_delay > max_delay {
            errors.push("initial_delay: longer than max_delay".into());
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(PreflightRetry {
            max_attempts: self.max_attempts,
            max_wait,
            initial_delay,
            max_delay,
        })
    }

    /// The limits for a scene: its own over these. An `initial_delay` beyond
    /// the merged `max_delay` is capped by it; settings that don't resolve
    /// (they're checked when saved) fall back to the built-in defaults.
    pub(crate) fn for_scene(&self, defaults: &SceneDefaults) -> PreflightRetry {
        let mut merged = self.clone();
        if let Some(o) = &defaults.preflight_retry {
            merged.max_attempts = o.max_attempts.unwrap_or(merged.max_attempts);
            merged.max_wait = o.max_wait.clone().unwrap_or(merged.max_wait);
            merged.initial_delay = o.initial_delay.clone().unwrap_or(merged.initial_delay);
            merged.max_delay = o.max_delay.clone().unwrap_or(merged.max_delay);
            if let (Ok(initial), Ok(max)) = (
                parse_duration(&merged.initial_delay),
                parse_duration(&merged.max_delay),
            ) && initial > max
            {
                merged.initial_delay = merged.max_delay.clone();
            }
        }
        merged.resolve().unwrap_or_else(|errors| {
            log::warn!("preflight_retry: {}; using the defaults", errors.join("; "));
            Self::default()
                .resolve()
                .expect("the default limits are valid")
        })
    }
}

/// Upper bound for `runtime.delivery.max_attempts`.
pub(crate) const MAX_DELIVERY_ATTEMPTS: u64 = 1000;

/// Upper bound for `runtime.threads`.
pub(crate) const MAX_THREADS: u32 = 4096;

/// Upper bound for `runtime.credit_window`.
pub(crate) const MAX_CREDIT_WINDOW: u32 = 1_000_000;

/// Lower bound for `runtime.credit_bytes` and `max_unacked_bytes`.
pub(crate) const MIN_FLOW_BYTES: u64 = 1024;

impl RuntimeConfig {
    fn is_empty(&self) -> bool {
        *self == RuntimeConfig::default()
    }

    /// Parses a `runtime` block (node config or manifest `runtime_defaults`).
    pub(crate) fn parse(value: &Value) -> Result<Self, String> {
        serde_json::from_value(value.clone()).map_err(|e| e.to_string())
    }

    /// The node's explicit queue policy, if any.
    pub(crate) fn when_full(&self) -> Option<WhenFull> {
        self.queue.as_ref().and_then(|q| q.when_full)
    }

    /// Range and consistency checks; `prefix` labels the errors (e.g. `runtime`).
    pub(crate) fn validate(&self, prefix: &str) -> Vec<String> {
        let mut errors = vec![];
        if self.max_restarts.is_some_and(|max| max < -1) {
            errors.push(format!(
                "{prefix}.max_restarts must be -1 (try forever), 0 or more"
            ));
        }
        let mut positive = |name: &str, value: Option<u64>| {
            if value == Some(0) {
                errors.push(format!("{prefix}.{name} must be at least 1"));
            }
        };
        positive("init_timeout_ms", self.init_timeout_ms);
        positive("reconnect_timeout_ms", self.reconnect_timeout_ms);
        positive("restart_delay_ms", self.restart_delay_ms);
        positive("kill_grace_ms", self.kill_grace_ms);
        positive("shutdown_grace_ms", self.shutdown_grace_ms);
        if let Some(backoff) = &self.restart_backoff {
            positive("restart_backoff.max_delay_ms", backoff.max_delay_ms);
            positive("restart_backoff.reset_after_ms", backoff.reset_after_ms);
        }
        if let Some(delivery) = &self.delivery {
            positive("delivery.max_attempts", delivery.max_attempts);
        }
        if let Some(queue) = &self.queue {
            positive("queue.capacity", queue.capacity);
            positive("queue.max_bytes", queue.max_bytes);
            positive("queue.max_event_bytes", queue.max_event_bytes);
            positive("queue.block_timeout_ms", queue.block_timeout_ms);
            positive("queue.max_evictions", queue.max_evictions);
            if let Some(spill) = &queue.spill {
                positive("queue.spill.memory_max_events", spill.memory_max_events);
                positive("queue.spill.memory_max_bytes", spill.memory_max_bytes);
                positive("queue.spill.disk_max_events", spill.disk_max_events);
                positive("queue.spill.disk_max_bytes", spill.disk_max_bytes);
                positive("queue.spill.write_batch", spill.write_batch);
                positive("queue.spill.index_max_events", spill.index_max_events);
            }
        }
        if let Some(dedup) = &self.dedup {
            errors.extend(dedup.validate(prefix));
        }
        if let Some(n) = self.threads
            && n > MAX_THREADS
        {
            errors.push(format!("{prefix}.threads can't exceed {MAX_THREADS}"));
        }
        if let Some(n) = self.credit_window
            && !(1..=MAX_CREDIT_WINDOW).contains(&n)
        {
            errors.push(format!(
                "{prefix}.credit_window must be 1 to {MAX_CREDIT_WINDOW}"
            ));
        }
        for (key, n) in [
            ("credit_bytes", self.credit_bytes),
            ("max_unacked_bytes", self.max_unacked_bytes),
        ] {
            if let Some(n) = n
                && n < MIN_FLOW_BYTES
            {
                errors.push(format!("{prefix}.{key} must be at least {MIN_FLOW_BYTES}"));
            }
        }
        if let Some(r) = &self.requests {
            if let Some(cpu) = r.cpu
                && !(cpu > 0.0 && cpu <= f64::from(MAX_THREADS))
            {
                errors.push(format!(
                    "{prefix}.requests.cpu must be more than 0 and at most {MAX_THREADS}"
                ));
            }
            if r.memory_bytes == Some(0) {
                errors.push(format!("{prefix}.requests.memory_bytes must be at least 1"));
            }
        }
        if let Some(n) = self.delivery.as_ref().and_then(|d| d.max_attempts)
            && n > MAX_DELIVERY_ATTEMPTS
        {
            errors.push(format!(
                "{prefix}.delivery.max_attempts can't exceed {MAX_DELIVERY_ATTEMPTS}"
            ));
        }
        if let Some(t) = self.reconnect_timeout_ms
            && t <= PLUGIN_MAX_RECONNECT_BACKOFF_MS
        {
            errors.push(format!(
                "{prefix}.reconnect_timeout_ms must be longer than the plugins' maximum reconnect backoff ({PLUGIN_MAX_RECONNECT_BACKOFF_MS} ms)"
            ));
        }
        if let Some(m) = self.restart_backoff.as_ref().and_then(|b| b.multiplier)
            && !(m > 1.0 && m.is_finite())
        {
            errors.push(format!(
                "{prefix}.restart_backoff.multiplier must be greater than 1"
            ));
        }
        if let Some(queue) = &self.queue {
            if let (Some(event), Some(total)) = (queue.max_event_bytes, queue.max_bytes)
                && event > total
            {
                errors.push(format!(
                    "{prefix}.queue.max_event_bytes can't exceed queue.max_bytes"
                ));
            }
            if let Some(w) = queue.spill.as_ref().and_then(|s| s.refill_watermark)
                && !(w > 0.0 && w < 1.0)
            {
                errors.push(format!(
                    "{prefix}.queue.spill.refill_watermark must be between 0 and 1"
                ));
            }
            for (key, store) in [
                ("store", &queue.store),
                ("spill_store", &queue.spill_store),
                ("durable_store", &queue.durable_store),
                ("cool_store", &queue.cool_store),
            ] {
                if let Some(store) = store
                    && !store_name_valid(store)
                {
                    errors.push(format!(
                        "{prefix}.queue.{key}: a store name is letters, digits, '_' and '-'"
                    ));
                }
            }
        }
        errors
    }
}

/// A store name as `[stores.<name>]` allows it.
pub(crate) fn store_name_valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// What the node's plugin says about its configuration.
pub(crate) struct PluginRules<'a> {
    pub launch_args_schema: Option<&'a jsonschema::Validator>,
    pub launch_spec: &'a LaunchSpec,
    /// Per-node payload schemas and code fields (manifest version 2).
    pub node: Option<&'a NodeRules>,
}

impl NodeConfig {
    /// Parses a node's `config` JSON (`null` = all defaults).
    pub(crate) fn parse(value: &Value) -> Result<Self, String> {
        if value.is_null() {
            return Ok(Self::default());
        }
        if !value.is_object() {
            return Err("config must be a JSON object".into());
        }
        serde_json::from_value(value.clone()).map_err(|e| format!("config: {e}"))
    }

    /// Validates the config against the hub's rules and the plugin's manifest.
    pub(crate) fn validate(&self, plugin: &PluginRules, defaults: &SceneDefaults) -> Vec<String> {
        let mut errors = self.validate_own();
        errors.extend(crate::modules::inject::lua_problems(&self.inject));
        if let Some(missing) = self.missing_token(defaults) {
            errors.push(missing);
        }
        if let Some(unsupported) = self.unsupported() {
            errors.push(unsupported);
        }
        if let Some(problem) = plugin.node.and_then(|n| n.launch_problem(self.launch)) {
            errors.push(problem);
        }
        let node_schemas = plugin.node.is_some_and(|n| n.has_node_schemas());
        match self.launch {
            LaunchMode::Local => {
                errors.extend(
                    manifest::validate_launch_args(
                        plugin.launch_args_schema,
                        plugin.launch_spec,
                        &self.launch_args,
                    )
                    .into_iter()
                    .map(|e| format!("config.{e}")),
                );
                if let Some(code) = plugin.node.and_then(|n| n.code_problems(&self.launch_args)) {
                    errors.extend(code.into_iter().map(|e| format!("config.{e}")));
                }
            }
            LaunchMode::Remote if self.configurator.is_some() => {
                if plugin.launch_spec.configured_fields().is_empty() {
                    errors.push("config.configurator: the plugin has no configurator (manifest `configurator`)".into());
                }
                if let Some(missing) = self.configurator.as_ref().and_then(|c| c.missing_secret()) {
                    errors.push(missing);
                }
            }
            LaunchMode::Remote if !self.launch_args.is_null() && !node_schemas => errors.push(
                "config.launch_args is only used for local nodes (and for a remote node's payload schemas, which this plugin doesn't take); a remote plugin gets its arguments from whoever starts it".into(),
            ),
            LaunchMode::Remote => {}
        }
        if node_schemas && let Some(node) = plugin.node {
            errors.extend(
                node.node_schema_problems(&self.launch_args)
                    .into_iter()
                    .map(|e| format!("config.{e}")),
            );
        }
        errors
    }

    /// The checks that don't need the plugin, and allow a remote node's token
    /// to be missing: what a scene import requires (the plugin may not be
    /// installed, and exports leave tokens out by default).
    pub(crate) fn validate_own(&self) -> Vec<String> {
        let mut errors = self.runtime.validate("config.runtime");
        errors.extend(crate::modules::inject::validate(&self.inject));
        if let Some(p) = &self.partition {
            errors.extend(p.validate());
        }
        if let Some(r) = &self.replicas {
            errors.extend(r.validate("config.replicas"));
        }
        if let Some(d) = &self.delivery {
            errors.extend(d.validate());
        }
        match self.launch {
            LaunchMode::Local => {
                if self.token.is_some() {
                    errors.push(
                        "config.token is only for remote nodes; local plugins get a fresh token per launch".into(),
                    );
                }
                if self.remote_id.is_some() {
                    errors.push(
                        "config.remote_id is only for remote nodes; a local plugin is started with its node id".into(),
                    );
                }
                if self.configurator.is_some() {
                    errors.push(
                        "config.configurator is only for remote nodes; a local node's configurator runs from its plugin's package".into(),
                    );
                }
                if self.auth.is_some() || self.require_tls.is_some() || self.tls.is_some() {
                    errors.push(
                        "config.auth, config.require_tls and config.tls are only for remote nodes; local plugins use a per-launch token over loopback".into(),
                    );
                }
            }
            LaunchMode::Remote => {
                if let Some(t) = &self.token
                    && t.chars().count() < MIN_TOKEN_LEN
                {
                    errors.push(format!(
                        "config.token must be at least {MIN_TOKEN_LEN} characters"
                    ));
                }
                if let Some(id) = &self.remote_id
                    && !is_valid_remote_id(id)
                {
                    errors.push(format!(
                        "config.remote_id must be 1 to {MAX_REMOTE_ID_LEN} characters of letters, digits, '.', '_', ':' and '-'"
                    ));
                }
                if let Some(c) = &self.configurator {
                    errors.extend(c.validate());
                }
                if let Some(pin) = self
                    .tls
                    .as_ref()
                    .and_then(|t| t.client_cert_sha256.as_ref())
                    && normalize_fingerprint(pin).is_none()
                {
                    errors.push(
                        "config.tls.client_cert_sha256 must be a SHA-256 fingerprint: 64 hex digits (colons allowed)".into(),
                    );
                }
            }
        }
        errors
    }

    /// The problem if this is a remote node with token auth but no token.
    pub(crate) fn missing_token(&self, defaults: &SceneDefaults) -> Option<String> {
        (self.launch == LaunchMode::Remote
            && self.remote_auth(defaults) == RemoteAuth::Token
            && self.token.is_none())
        .then(|| "config.token is required for remote nodes with token auth".to_string())
    }

    /// The problem if this server can't run the node: a remote node on a
    /// server built without remote support (the `remote` feature).
    pub(crate) fn unsupported(&self) -> Option<String> {
        (cfg!(not(feature = "remote")) && self.launch == LaunchMode::Remote).then(|| {
            "remote nodes aren't supported: this server was built without the remote feature"
                .to_string()
        })
    }

    pub(crate) fn remote_auth(&self, defaults: &SceneDefaults) -> RemoteAuth {
        self.auth
            .or(defaults.remote_auth)
            .unwrap_or(RemoteAuth::Token)
    }

    /// How the hub checks this remote node's plugin. `tls_available`: the
    /// hub has a TLS listener (then token auth requires TLS by default).
    pub(crate) fn effective_auth(
        &self,
        defaults: &SceneDefaults,
        tls_available: bool,
    ) -> EffectiveAuth {
        match self.remote_auth(defaults) {
            RemoteAuth::Token => EffectiveAuth::Token {
                require_tls: self
                    .require_tls
                    .or(defaults.require_tls)
                    .unwrap_or(tls_available),
            },
            RemoteAuth::Mtls => EffectiveAuth::Mtls {
                pin: self
                    .tls
                    .as_ref()
                    .and_then(|t| t.client_cert_sha256.as_deref())
                    .and_then(normalize_fingerprint),
            },
        }
    }

    /// The id the node's plugin sends in `Initialize`: the `remote_id` of a
    /// remote node, else the node id.
    pub(crate) fn instance_id<'a>(&'a self, node_id: &'a str) -> &'a str {
        match (self.launch, &self.remote_id) {
            (LaunchMode::Remote, Some(remote_id)) => remote_id,
            _ => node_id,
        }
    }

    /// The config as JSON, without the token (for API responses).
    pub(crate) fn redacted(&self) -> Value {
        let mut copy = self.clone();
        copy.token = None;
        copy.configurator = copy.configurator.map(|c| c.without_secrets());
        serde_json::to_value(copy).expect("config serializes")
    }
}

fn is_valid_remote_id(id: &str) -> bool {
    (1..=MAX_REMOTE_ID_LEN).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_scenes_drain_timeout_is_checked() {
        let with = |t: &str| SceneDefaults {
            drain_timeout: Some(t.into()),
            ..Default::default()
        };
        assert!(with("45s").validate().is_empty());
        assert_eq!(with("45s").drain_timeout(), Some(Duration::from_secs(45)));
        assert!(with("0s").validate()[0].starts_with("defaults.drain_timeout: "));
        assert_eq!(
            with("25h").validate(),
            ["defaults.drain_timeout: between 1s and 1d"]
        );
        assert!(with("soon").validate()[0].starts_with("defaults.drain_timeout: "));
        assert_eq!(SceneDefaults::default().drain_timeout(), None);
    }

    #[test]
    fn remote_auth_follows_the_node_then_the_scene_then_the_listener() {
        let parse = |v: Value| NodeConfig::parse(&v).unwrap();
        let none = SceneDefaults::default();
        let mtls_scene = SceneDefaults {
            remote_auth: Some(RemoteAuth::Mtls),
            require_tls: Some(false),
            ..Default::default()
        };
        let token_node = parse(json!({"launch": "remote", "token": "a-long-enough-token"}));
        // Token nodes require TLS once the hub has a TLS listener.
        assert_eq!(
            token_node.effective_auth(&none, true),
            EffectiveAuth::Token { require_tls: true }
        );
        assert_eq!(
            token_node.effective_auth(&none, false),
            EffectiveAuth::Token { require_tls: false }
        );
        // The scene says mtls; a node can say token, and the scene's
        // require_tls applies to it.
        assert_eq!(
            token_node.effective_auth(&mtls_scene, true),
            EffectiveAuth::Mtls { pin: None }
        );
        let back_to_token =
            parse(json!({"launch": "remote", "auth": "token", "token": "a-long-enough-token"}));
        assert_eq!(
            back_to_token.effective_auth(&mtls_scene, true),
            EffectiveAuth::Token { require_tls: false }
        );
        // mtls needs no token; token auth does.
        let mtls = parse(json!({"launch": "remote", "auth": "mtls",
            "tls": {"client_cert_sha256": "AB:".repeat(31) + "AB"}}));
        assert_eq!(mtls.missing_token(&none), None);
        assert!(
            parse(json!({"launch": "remote"}))
                .missing_token(&none)
                .is_some()
        );
        assert!(
            parse(json!({"launch": "remote"}))
                .missing_token(&mtls_scene)
                .is_none()
        );
        assert_eq!(
            mtls.effective_auth(&none, true),
            EffectiveAuth::Mtls {
                pin: Some("ab".repeat(32))
            }
        );
    }

    #[test]
    fn remote_auth_settings_are_checked() {
        let errors = |v: Value| NodeConfig::parse(&v).unwrap().validate_own();
        assert!(errors(json!({"auth": "mtls"}))[0].contains("only for remote nodes"));
        assert!(errors(json!({"require_tls": true}))[0].contains("only for remote nodes"));
        assert!(
            errors(json!({"launch": "remote", "tls": {"client_cert_sha256": "nope"}}))[0]
                .contains("64 hex digits")
        );
        assert!(NodeConfig::parse(&json!({"launch": "remote", "auth": "password"})).is_err());
        assert_eq!(
            normalize_fingerprint(&"0F".repeat(32)),
            Some("0f".repeat(32))
        );
        assert_eq!(normalize_fingerprint("0f"), None);
    }

    fn no_schema() -> PluginRules<'static> {
        static FLAGS: std::sync::LazyLock<LaunchSpec> = std::sync::LazyLock::new(LaunchSpec::flags);
        PluginRules {
            launch_args_schema: None,
            launch_spec: &FLAGS,
            node: None,
        }
    }

    #[test]
    fn dedup_settings_are_checked() {
        let problems = |v: serde_json::Value| {
            let d: DedupConfig = serde_json::from_value(v).unwrap();
            d.validate("config.runtime")
        };
        let ok =
            serde_json::json!({"key": ["order.id"], "window": "10m", "max_keys": 5, "store": true});
        assert_eq!(problems(ok), Vec::<String>::new());
        for (config, says) in [
            (serde_json::json!({}), "config.runtime.dedup: needs a key"),
            (
                serde_json::json!({"key": ["a"], "window": "31d"}),
                "config.runtime.dedup.window: between",
            ),
            (
                serde_json::json!({"key": ["a"], "window": "soon"}),
                "config.runtime.dedup.window:",
            ),
            (
                serde_json::json!({"key": ["a"], "max_keys": 0}),
                "config.runtime.dedup.max_keys: 1 to",
            ),
            (
                serde_json::json!({"key": ["a["]}),
                "config.runtime.dedup.key",
            ),
            (
                serde_json::json!({"key": ["a"], "template": "{{ a }}"}),
                "config.runtime.dedup: one of key, template and lua, not several",
            ),
        ] {
            let found = problems(config.clone());
            assert!(
                found.iter().any(|p| p.starts_with(says)),
                "{config}: {found:?}"
            );
        }
    }

    #[test]
    fn full_config_parses_and_validates() {
        let cfg = NodeConfig::parse(&json!({
            "launch": "local",
            "runtime": {
                "init_timeout_ms": 10000, "reconnect_timeout_ms": 60000, "restart_delay_ms": 5000,
                "restart_backoff": {"multiplier": 2.0, "max_delay_ms": 300000, "reset_after_ms": 300000},
                "kill_grace_ms": 2000, "max_restarts": null, "shutdown_grace_ms": 10000,
                "queue": {"capacity": 1024, "max_bytes": 67108864, "max_event_bytes": 16777216,
                          "when_full": "drop_oldest", "block_timeout_ms": 30000, "max_evictions": 16,
                          "spill": {"enabled": true, "memory_max_events": 256, "memory_max_bytes": 8388608,
                                    "disk_max_events": 1000000, "disk_max_bytes": 1073741824,
                                    "refill_watermark": 0.25, "write_batch": 256, "index_max_events": 65536}}
            },
            "launch_args": {"http_timeout_seconds": 60}
        }))
        .unwrap();
        assert_eq!(cfg.runtime.when_full(), Some(WhenFull::DropOldest));
        assert!(
            cfg.validate(&no_schema(), &SceneDefaults::default())
                .is_empty()
        );
        assert_eq!(
            NodeConfig::parse(&Value::Null).unwrap(),
            NodeConfig::default()
        );
    }

    #[cfg(feature = "remote")] // creates remote nodes
    #[test]
    fn remote_id_rules_and_the_instance_id() {
        let remote = |extra: serde_json::Value| {
            let mut config = json!({"launch": "remote", "token": "a-long-enough-shared-secret"});
            config
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            NodeConfig::parse(&config).unwrap()
        };
        let cfg = remote(json!({"remote_id": "plant-7:sensor_gw.1"}));
        assert!(
            cfg.validate(&no_schema(), &SceneDefaults::default())
                .is_empty()
        );
        assert_eq!(cfg.instance_id("node-1"), "plant-7:sensor_gw.1");
        assert_eq!(
            remote(json!({})).instance_id("node-1"),
            "node-1",
            "defaults to the node id"
        );
        for bad in [
            "",
            "has space",
            "ünïcode",
            &"x".repeat(MAX_REMOTE_ID_LEN + 1),
        ] {
            let errors =
                remote(json!({"remote_id": bad})).validate(&no_schema(), &SceneDefaults::default());
            assert!(
                errors[0].contains("config.remote_id must be"),
                "{bad:?}: {errors:?}"
            );
        }
        let local = NodeConfig::parse(&json!({"remote_id": "x"})).unwrap();
        assert!(
            local.validate(&no_schema(), &SceneDefaults::default())[0]
                .contains("only for remote nodes")
        );
        assert_eq!(local.instance_id("node-1"), "node-1");

        // An import accepts a remote node without its token; enabling doesn't.
        let tokenless = NodeConfig::parse(&json!({"launch": "remote"})).unwrap();
        assert!(tokenless.validate_own().is_empty());
        assert_eq!(
            tokenless.validate(&no_schema(), &SceneDefaults::default()),
            ["config.token is required for remote nodes with token auth"]
        );
    }

    #[test]
    fn unknown_keys_and_wrong_types_are_rejected() {
        for bad in [
            json!({"lanch": "local"}),
            json!({"runtime": {"init_timeout": 5}}),
            json!({"runtime": {"init_timeout_ms": -5}}),
            json!({"runtime": {"init_timeout_ms": 1.5}}),
            json!({"runtime": {"queue": {"when_full": "panic"}}}),
            json!({"launch": "elsewhere"}),
            json!([1]),
        ] {
            assert!(NodeConfig::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn runtime_ranges() {
        let cfg = NodeConfig::parse(&json!({"runtime": {
            "init_timeout_ms": 0, "reconnect_timeout_ms": 30000, "max_restarts": -2,
            "restart_backoff": {"multiplier": 1.0},
            "queue": {"max_event_bytes": 10, "max_bytes": 5, "max_evictions": 0, "spill": {"refill_watermark": 1.5, "write_batch": 0, "index_max_events": 0}}
        }}))
        .unwrap();
        let errors = cfg.validate(&no_schema(), &SceneDefaults::default());
        assert!(
            errors.iter().any(|e| e.contains("max_restarts must be -1")),
            "{errors:?}"
        );
        for fragment in [
            "runtime.init_timeout_ms must be at least 1",
            "reconnect_timeout_ms must be longer",
            "multiplier must be greater than 1",
            "max_event_bytes can't exceed",
            "refill_watermark must be between 0 and 1",
            "spill.write_batch must be at least 1",
            "spill.index_max_events must be at least 1",
            "queue.max_evictions must be at least 1",
        ] {
            assert!(
                errors.iter().any(|e| e.contains(fragment)),
                "missing {fragment:?}: {errors:?}"
            );
        }
    }

    #[cfg(feature = "remote")] // creates remote nodes
    #[test]
    fn launch_mode_rules() {
        let local_with_token = NodeConfig::parse(&json!({"token": "x".repeat(20)})).unwrap();
        assert!(
            local_with_token.validate(&no_schema(), &SceneDefaults::default())[0]
                .contains("only for remote nodes")
        );

        let remote = |extra: Value| {
            let mut cfg = json!({"launch": "remote"});
            cfg.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            NodeConfig::parse(&cfg)
                .unwrap()
                .validate(&no_schema(), &SceneDefaults::default())
        };
        assert!(remote(json!({}))[0].contains("token is required"));
        assert!(remote(json!({"token": "short"}))[0].contains("at least 16"));
        assert!(remote(json!({"token": "a-long-enough-shared-secret"})).is_empty());
        let errors =
            remote(json!({"token": "a-long-enough-shared-secret", "launch_args": {"x": 1}}));
        assert!(errors[0].contains("only used for local nodes"));
    }

    #[test]
    fn launch_args_follow_the_plugin() {
        let schema = jsonschema::validator_for(&json!({
            "type": "object", "properties": {"t": {"type": "integer"}}, "additionalProperties": false
        }))
        .unwrap();
        let spec = LaunchSpec::flags();
        let rules = PluginRules {
            launch_args_schema: Some(&schema),
            launch_spec: &spec,
            node: None,
        };
        let ok = NodeConfig::parse(&json!({"launch_args": {"t": 1}})).unwrap();
        assert!(ok.validate(&rules, &SceneDefaults::default()).is_empty());
        let bad = NodeConfig::parse(&json!({"launch_args": {"t": "x", "port": 1}})).unwrap();
        let errors = bad.validate(&rules, &SceneDefaults::default());
        assert!(
            errors.iter().all(|e| e.starts_with("config.launch_args")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("--port is set by the hub")),
            "{errors:?}"
        );
    }

    #[test]
    fn redaction_drops_the_token() {
        let cfg =
            NodeConfig::parse(&json!({"launch": "remote", "token": "a-long-enough-shared-secret"}))
                .unwrap();
        assert_eq!(cfg.redacted(), json!({"launch": "remote"}));
    }
}
