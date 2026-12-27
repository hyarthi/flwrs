//! A node's keyed state in tables of its own (feature `state`): what the
//! server's state store (`STATE`, through the hub) and plugins' own durable
//! backends share. Each node has a dedicated set of tables, so one node's
//! load never contends with another's:
//!
//! - `<prefix>_state` (key, value, expiry ms): keys sort by their UTF-8 bytes;
//! - `<prefix>_outbox` (id, data, seq, time): what a commit recorded under an
//!   id (an input's event id), so a redelivery isn't applied twice;
//! - `<prefix>_meta` (one row: the node's scene and node ids, its totals,
//!   the outbox's last seq, and the **fence**: the highest ownership epoch
//!   seen). Commits lock it, so a node's commits go one at a time, and are
//!   refused once a newer owner raised the fence;
//! - `<prefix>_fences` (slot, epoch): a partitioned scene's fences per slot,
//!   for a node whose slots several instances hold at different epochs
//!   ([`Fence::Slot`]). Keys aren't the slots': a plugin keys its state by
//!   what decides an event's slot, so each key is written from one slot.
//!
//! The operations work on a connection the caller holds, per backend:
//! [`sqlite`] (rusqlite), [`postgres`] (tokio-postgres), [`mysql`]
//! (mysql_async).

#[cfg(feature = "state-mysql")]
pub mod mysql;
#[cfg(feature = "node-state")]
pub mod node;
#[cfg(feature = "state-postgres")]
pub mod postgres;
#[cfg(feature = "state-sqlite")]
pub mod sqlite;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};

/// Longest key, in bytes.
pub const MAX_KEY_BYTES: usize = 1024;
/// Longest outbox id, in bytes.
pub const MAX_OUTBOX_ID_BYTES: usize = 512;

/// A node's ceilings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_keys: u64,
    pub max_bytes: u64,
}

/// What a commit checks and keeps besides its changes.
#[derive(Debug, Clone, Copy)]
pub struct Rules {
    pub limits: Limits,
    /// Outbox records kept (the newest).
    pub outbox_window: u64,
    /// Outbox records written before this (ms) go.
    pub outbox_oldest: i64,
}

/// A key's new value and its expiry (ms since the Unix epoch).
pub type Value = (Vec<u8>, Option<i64>);

/// One commit: changes by key (`None` = deleted) and an outbox record (id,
/// data).
#[derive(Debug, Clone, Default)]
pub struct Commit {
    pub changes: BTreeMap<String, Option<Value>>,
    pub outbox: Option<(String, Vec<u8>)>,
}

/// A node's totals: keys, and the bytes of its keys and values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub keys: u64,
    pub bytes: u64,
}

/// A limit a commit would break.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Broken {
    Keys { would: u64, max: u64 },
    Bytes { would: u64, max: u64 },
}

impl Broken {
    /// For people: which limit, named as its setting.
    pub fn message(&self, keys_setting: &str, bytes_setting: &str) -> String {
        match self {
            Self::Keys { would, max } => {
                format!("the node would keep {would} keys; at most {max} ({keys_setting})")
            }
            Self::Bytes { would, max } => {
                format!("the node would keep {would} bytes; at most {max} ({bytes_setting})")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Committed {
    Applied(Usage),
    /// The outbox id was recorded before: its data; nothing applied.
    AlreadyApplied(Vec<u8>),
    /// A limit; nothing applied.
    Refused(Broken),
    /// The fence stands at another epoch than the commit's; nothing applied.
    Fenced {
        theirs: i64,
    },
}

/// A page of entries and whether more follow.
pub type Page = (Vec<(String, Vec<u8>)>, bool);

/// The size a key and its value count for.
pub fn entry_size(key: &str, value_len: usize) -> u64 {
    (key.len() + value_len) as u64
}

/// The totals after `commit`, given `usage` and the sizes its changed keys
/// have now (absent: not kept). Only growth is refused.
pub fn plan(
    usage: Usage,
    old: &HashMap<String, u64>,
    commit: &Commit,
    limits: Limits,
) -> Result<Usage, Broken> {
    let (mut keys, mut bytes) = (usage.keys as i128, usage.bytes as i128);
    for (key, change) in &commit.changes {
        if let Some(size) = old.get(key) {
            keys -= 1;
            bytes -= *size as i128;
        }
        if let Some((value, _)) = change {
            keys += 1;
            bytes += entry_size(key, value.len()) as i128;
        }
    }
    let after = Usage {
        keys: keys.max(0) as u64,
        bytes: bytes.max(0) as u64,
    };
    let grows = after.keys > usage.keys || after.bytes > usage.bytes;
    if grows && after.keys > limits.max_keys {
        return Err(Broken::Keys {
            would: after.keys,
            max: limits.max_keys,
        });
    }
    if grows && after.bytes > limits.max_bytes {
        return Err(Broken::Bytes {
            would: after.bytes,
            max: limits.max_bytes,
        });
    }
    Ok(after)
}

/// Where a node's tables are: a schema (MySQL: a database; SQLite: none,
/// the connection's file) and the tables' name prefix.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Tables {
    pub schema: Option<String>,
    pub prefix: String,
}

impl Tables {
    /// Checks the names: the prefix 1–40 of `[a-z0-9_]`, starting with a
    /// letter or `_`; the schema 1–63 bytes without quotes or NUL.
    pub fn new(schema: Option<&str>, prefix: &str) -> Result<Self, String> {
        let ok = !prefix.is_empty()
            && prefix.len() <= 40
            && prefix
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
            && prefix
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if !ok {
            return Err(format!(
                "table prefix {prefix:?}: 1-40 lower-case letters, digits and underscores"
            ));
        }
        if let Some(schema) = schema {
            check_schema(schema)?;
        }
        Ok(Self {
            schema: schema.map(str::to_string),
            prefix: prefix.to_string(),
        })
    }

    /// The prefix for a node, by its identity (e.g. `scene/node`, or an
    /// instance id): `n_` + 20 hex digits of its SHA-256.
    pub fn node_prefix(identity: &str) -> String {
        format!("n_{}", &sha256::digest(identity)[..20])
    }
}

/// A schema (database) name we can quote: 1–63 bytes, no quotes, backticks
/// or NUL.
pub fn check_schema(schema: &str) -> Result<(), String> {
    if schema.is_empty() || schema.len() > 63 || schema.contains(['"', '`', '\0']) {
        return Err(format!(
            "schema {schema:?}: 1-63 bytes without quotes, backticks or NUL"
        ));
    }
    Ok(())
}

/// Keys of 1..=[`MAX_KEY_BYTES`] bytes.
pub fn check_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(format!(
            "a key must have 1..{MAX_KEY_BYTES} bytes (one has {})",
            key.len()
        ));
    }
    Ok(())
}

/// What a commit is fenced by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fence {
    /// The node's fence (its meta row), at this epoch.
    Node(i64),
    /// One slot's (`<prefix>_fences`), at this epoch: a partitioned scene's
    /// node, whose instances hold their slots at epochs of their own.
    Slot { slot: u32, epoch: i64 },
}

/// The outbox seq below which records go (the window's oldest kept is the
/// next one).
#[cfg_attr(
    not(any(
        feature = "state-sqlite",
        feature = "state-postgres",
        feature = "state-mysql"
    )),
    allow(dead_code, reason = "the backends' only")
)]
fn trim_below(seq: i64, window: u64) -> i64 {
    seq.saturating_sub(window.min(i64::MAX as u64) as i64)
}
