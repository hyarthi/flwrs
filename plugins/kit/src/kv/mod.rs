//! Key-value stores behind one trait, [`KvBackend`]: SQLite (a file,
//! feature `kv-sqlite`) and Redis (Valkey and other compatible servers;
//! standalone, Sentinel or Cluster; feature `kv-redis`). A backend applies a
//! list of [`Step`]s atomically, in order, with the event's id as an
//! idempotency key: a known key gets the results stored for it the first
//! time, so a redelivered event changes nothing twice.
//!
//! A step that fails (`incr` on a value that isn't a number, a value of
//! another Redis type) or a required `get` that finds nothing **stops** the
//! batch: the steps before it stay done, the rest don't run, and the results
//! (ending with [`StepResult::Stopped`]) are stored like any others. Both
//! backends behave alike: neither rolls back.

#[cfg(test)]
pub mod conformance;
#[cfg(feature = "kv-node")]
pub mod node;
#[cfg(feature = "kv-redis")]
pub mod redis;
#[cfg(feature = "kv-sqlite")]
pub mod sqlite;

use serde::Deserialize;
use std::path::Path;
use std::time::Duration;

/// What a step does to its key.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// The value; `required`: a missing key stops the batch.
    Get {
        required: bool,
    },
    Set {
        value: Vec<u8>,
        ttl: Option<Duration>,
        when: When,
    },
    Delete,
    /// Adds to a number (decimal text; a missing key is 0). `ttl`: given
    /// when the key is created.
    Incr {
        by: Number,
        ttl: Option<Duration>,
    },
    Exists,
}

/// When a `set` writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    #[default]
    Always,
    IfAbsent,
    IfPresent,
}

/// An integer or a float: what `incr` adds and gives.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Number {
    Int(i64),
    Float(f64),
}

impl Number {
    /// As stored: decimal text.
    pub fn text(&self) -> String {
        match self {
            Number::Int(n) => n.to_string(),
            Number::Float(f) => f.to_string(),
        }
    }

    /// Stored text as this kind of number.
    pub fn parse_like(&self, text: &str) -> Option<Number> {
        let text = text.trim();
        match self {
            Number::Int(_) => text.parse().ok().map(Number::Int),
            Number::Float(_) => text
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .map(Number::Float),
        }
    }
}

/// One step: an operation on a key (without the namespace).
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub key: String,
    pub op: Op,
}

/// A step's result.
#[derive(Debug, Clone, PartialEq)]
pub enum StepResult {
    /// `get`: the value, if the key is there.
    Value(Option<Vec<u8>>),
    /// `set`: written; `delete`: removed; `exists`: there.
    Done(bool),
    /// `incr`: the new value.
    Number(Number),
    /// The batch stopped here: a required key was missing, or the step
    /// failed (the message). Always the last result.
    Stopped(String),
}

/// A backend's failure; `retryable`: it may work later (the server is
/// unreachable, busy, the disk is full).
#[derive(Debug, Clone, PartialEq)]
pub struct KvError {
    pub message: String,
    pub retryable: bool,
}

impl KvError {
    pub fn retryable(message: impl Into<String>) -> Self {
        KvError {
            message: message.into(),
            retryable: true,
        }
    }

    pub fn refused(message: impl Into<String>) -> Self {
        KvError {
            message: message.into(),
            retryable: false,
        }
    }
}

impl std::fmt::Display for KvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for KvError {}

/// A key-value store.
pub trait KvBackend: Send {
    /// For messages: `sqlite kv.db`, `redis redis://host:6379`.
    fn describe(&self) -> String;

    /// The steps, atomically and in order, on keys of `namespace`. With an
    /// `idempotency_key`, results are kept for `window`, and a key seen
    /// within it gets them again without running anything.
    fn apply(
        &mut self,
        namespace: &str,
        idempotency_key: Option<&str>,
        window: Duration,
        steps: &[Step],
    ) -> Result<Vec<StepResult>, KvError>;

    /// The slot the next batches are about (a node that several instances
    /// run, each its slots' share). Only the server's store keeps slots
    /// apart; the others ignore it.
    fn set_slot(&mut self, slot: Option<u32>) {
        let _ = slot;
    }

    /// The store can be reached (the pre-flight check).
    fn health(&mut self) -> Result<(), KvError>;
}

/// A namespace: letters, digits and `_ - . :` (Redis hash tags can't hold
/// braces).
pub fn check_namespace(namespace: &str) -> Result<(), String> {
    if namespace.is_empty() || namespace.len() > 128 {
        return Err("namespace: 1 to 128 characters".into());
    }
    if !namespace
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_-.:".contains(c))
    {
        return Err(format!(
            "namespace {namespace:?}: letters, digits and _ - . : only"
        ));
    }
    Ok(())
}

/// A backend's settings, tagged by `type`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BackendConfig {
    /// A SQLite file (relative: in the node's folder).
    Sqlite {
        #[serde(default = "default_path")]
        path: String,
        /// `full`: every batch on disk before it's acknowledged.
        #[serde(default)]
        sync: Sync,
    },
    #[cfg_attr(not(feature = "kv-redis"), allow(dead_code))]
    Redis(RedisConfig),
    /// Kept by the hub, in the server's state store: the node's own keys,
    /// moving with its scene.
    #[cfg(feature = "kv-node")]
    Server {},
    /// The node's own tables in a PostgreSQL or MySQL / MariaDB database.
    #[cfg(feature = "kv-node")]
    Database(crate::state::node::DatabaseConfig),
}

fn default_path() -> String {
    "kv.db".into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sync {
    #[default]
    Normal,
    Full,
}

/// A Redis server (or Valkey, KeyDB, …).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedisConfig {
    /// `standalone` (one URL), `cluster` (seed nodes) or `sentinel` (the
    /// sentinels, with `master`).
    #[serde(default)]
    pub mode: RedisMode,
    /// `redis://host:6379/0`, `rediss://…` for TLS.
    pub urls: Vec<String>,
    /// The master's name (sentinel).
    pub master: Option<String>,
    /// An ACL user (the password is a secret, given apart).
    pub username: Option<String>,
    /// Connecting, reading and writing, each (default 5 s).
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedisMode {
    #[default]
    Standalone,
    Cluster,
    Sentinel,
}

/// What a Redis connection needs besides its settings: the password and
/// TLS files (PEM), kept out of the settings (secrets, uploads).
#[derive(Debug, Clone, Default)]
pub struct RedisAuth {
    pub password: Option<String>,
    pub ca: Option<Vec<u8>>,
    pub cert: Option<Vec<u8>>,
    pub key: Option<Vec<u8>>,
}

impl BackendConfig {
    pub fn type_name(&self) -> &'static str {
        match self {
            BackendConfig::Sqlite { .. } => "sqlite",
            BackendConfig::Redis(_) => "redis",
            #[cfg(feature = "kv-node")]
            BackendConfig::Server {} => "server",
            #[cfg(feature = "kv-node")]
            BackendConfig::Database(_) => "database",
        }
    }

    /// Every problem with the settings, before anything is opened.
    pub fn check(&self) -> Vec<String> {
        let mut problems = vec![];
        match self {
            BackendConfig::Sqlite { path, .. } => {
                if path.is_empty() {
                    problems.push("backend.path: empty".into());
                }
            }
            BackendConfig::Redis(r) => {
                if r.urls.is_empty() {
                    problems.push("backend.urls: at least one".into());
                }
                for url in &r.urls {
                    if !(url.starts_with("redis://")
                        || url.starts_with("rediss://")
                        || url.starts_with("valkey://")
                        || url.starts_with("valkeys://"))
                    {
                        problems.push(format!(
                            "backend.urls: {url:?}: redis://, rediss://, valkey:// or valkeys://"
                        ));
                    }
                }
                match (r.mode, r.urls.len(), &r.master) {
                    (RedisMode::Standalone, n, _) if n > 1 => {
                        problems.push("backend.urls: one for mode standalone".into())
                    }
                    (RedisMode::Sentinel, _, None) => {
                        problems.push("backend.master: the master's name (mode sentinel)".into())
                    }
                    (RedisMode::Standalone | RedisMode::Cluster, _, Some(_)) => {
                        problems.push("backend.master: for mode sentinel".into())
                    }
                    _ => {}
                }
                if r.timeout_ms == Some(0) {
                    problems.push("backend.timeout_ms: at least 1".into());
                }
            }
            #[cfg(feature = "kv-node")]
            BackendConfig::Server {} => {}
            #[cfg(feature = "kv-node")]
            BackendConfig::Database(db) => problems.extend(db.check_at("backend")),
        }
        problems
    }

    /// Opens the backend; a relative SQLite path is in `base` (the node's
    /// folder). Redis connects lazily: a server that's down is a retryable
    /// error at the first batch, not here. The node state backends (`server`,
    /// `database`) open with their [`NodeStore`](crate::state::node::NodeStore):
    /// `node::NodeKv::new`.
    pub fn open(&self, base: &Path, auth: RedisAuth) -> Result<Box<dyn KvBackend>, KvError> {
        let _ = &auth;
        match self {
            #[cfg(feature = "kv-sqlite")]
            BackendConfig::Sqlite { path, sync } => {
                Ok(Box::new(sqlite::SqliteKv::open(&base.join(path), *sync)?))
            }
            #[cfg(feature = "kv-redis")]
            BackendConfig::Redis(config) => Ok(Box::new(redis::RedisKv::new(config, auth)?)),
            #[allow(unreachable_patterns)]
            other => {
                let _ = base;
                Err(KvError::refused(format!(
                    "this build has no {} backend",
                    other.type_name()
                )))
            }
        }
    }
}

/// Results as stored for an idempotency key (SQLite, the node state
/// backends), and read back.
#[cfg(any(feature = "kv-sqlite", feature = "kv-node"))]
mod stored {
    use super::{Number, StepResult};
    use serde_json::{Value as Json, json};

    pub fn encode(results: &[StepResult]) -> String {
        use base64::Engine as _;
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let items: Vec<Json> = results
            .iter()
            .map(|r| match r {
                StepResult::Value(Some(v)) => json!(["v", b64(v)]),
                StepResult::Value(None) => json!(["n"]),
                StepResult::Done(b) => json!(["b", b]),
                StepResult::Number(Number::Int(n)) => json!(["i", n]),
                StepResult::Number(Number::Float(f)) => json!(["f", f]),
                StepResult::Stopped(why) => json!(["s", why]),
            })
            .collect();
        Json::Array(items).to_string()
    }

    pub fn decode(text: &str) -> Option<Vec<StepResult>> {
        use base64::Engine as _;
        let items: Vec<Vec<Json>> = serde_json::from_str(text).ok()?;
        items
            .into_iter()
            .map(|item| {
                Some(match (item.first()?.as_str()?, item.get(1)) {
                    ("v", Some(Json::String(s))) => StepResult::Value(Some(
                        base64::engine::general_purpose::STANDARD.decode(s).ok()?,
                    )),
                    ("n", _) => StepResult::Value(None),
                    ("b", Some(b)) => StepResult::Done(b.as_bool()?),
                    ("i", Some(n)) => StepResult::Number(Number::Int(n.as_i64()?)),
                    ("f", Some(n)) => StepResult::Number(Number::Float(n.as_f64()?)),
                    ("s", Some(Json::String(s))) => StepResult::Stopped(s.clone()),
                    _ => return None,
                })
            })
            .collect()
    }
}
