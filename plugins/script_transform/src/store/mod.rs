//! The node's state, and the **outbox** that makes state changes happen
//! exactly once per input event.
//!
//! The hub delivers an unacknowledged event again (after a crash or a lost
//! connection) with the same `event_id`. Running the script again would apply
//! its `store`s twice. So each input's state changes, its outputs and its
//! event id are committed at once; a redelivered input is answered from the
//! outbox without running the script (`host::process_once`). State changes
//! are exactly once; outputs at least once (the redelivered outputs are the
//! stored ones). An input whose script neither read nor changed the state is
//! the exception: nothing is committed for it, and a redelivery runs the
//! script again.
//!
//! [`Store`] is backend-neutral: it keeps the input's changes ([`Writes`]),
//! checks keys and values, encodes them, and turns TTLs into expiry times.
//! Where the state lives is a [`StateBackend`]'s (`state.backend`): `local`,
//! a SQLite file in the node's folder (a move to another instance starts it
//! over); `server`, kept by the hub; `database`, the node's own tables in
//! a PostgreSQL or MySQL / MariaDB database (`state.database`), fenced by
//! the node's ownership epoch. The last two go through the kit's
//! [`NodeStore`] (`node.rs`).

mod node;
mod sqlite;

pub use flwrs_plugin_kit::state::node::{
    Backend, DatabaseConfig, NodeStore, StateArgs, manifest_state,
};
use std::sync::Arc;

/// Marks a failure of the state store itself (it didn't answer, or the
/// node's ownership moved on): such an event is rejected for redelivery,
/// whatever `on_error` says.
pub const UNAVAILABLE: &str = "state store unavailable";

use flwrs_plugin::schema::payload::{FieldValue, PluginPayload};
use flwrs_types::value::{self, Value};
use prost::Message;
use serde::Deserialize;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::Path;

/// The longest key.
pub const MAX_KEY_BYTES: usize = 256;

/// `state` settings of a node.
#[derive(Deserialize, Debug, Clone, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct StateSettings {
    /// Where the state lives.
    pub backend: Backend,
    /// `database`: the database, its schema and the tables' name.
    pub database: Option<DatabaseConfig>,
    /// Most keys at once; a `store` past it fails the event.
    pub max_keys: u64,
    /// Largest stored value (encoded).
    pub max_value_bytes: usize,
    /// Largest total of stored values.
    pub max_bytes: u64,
    /// SQLite only: `normal` (fast; a power loss can lose the last commits)
    /// or `full` (every commit on disk before the input is acknowledged).
    pub sync: Sync,
    /// How many recent inputs' outputs are kept for redeliveries.
    pub applied_window: u64,
    /// SQLite only: largest size on disk of the state file (with its WAL).
    /// At 90 % the oldest outbox records go (the redelivery window shrinks);
    /// the node's keys are never dropped, so when they alone fill it,
    /// commits that add data fail.
    pub max_file_bytes: u64,
}

impl Default for StateSettings {
    fn default() -> Self {
        Self {
            backend: Backend::Local,
            database: None,
            max_keys: 100_000,
            max_value_bytes: 64 * 1024,
            max_bytes: 256 * 1024 * 1024,
            sync: Sync::Normal,
            applied_window: 10_000,
            max_file_bytes: 1024 * 1024 * 1024,
        }
    }
}

impl StateSettings {
    /// Settings that only some backends take, set for one that doesn't.
    pub fn problems(&self) -> Vec<String> {
        let defaults = Self::default();
        let mut problems = vec![];
        if self.backend != Backend::Local {
            if self.sync != defaults.sync {
                problems.push("state.sync is a setting of the local backend".into());
            }
            if self.max_file_bytes != defaults.max_file_bytes {
                problems.push("state.max_file_bytes is a setting of the local backend".into());
            }
        }
        match (&self.backend, &self.database) {
            (Backend::Database, None) => {
                problems.push("state.database: the database (backend database)".into());
            }
            (Backend::Database, Some(db)) => problems.extend(db.check()),
            (_, Some(_)) => {
                problems.push("state.database is a setting of the database backend".into());
            }
            _ => {}
        }
        problems
    }
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Sync {
    #[default]
    Normal,
    Full,
}

/// A value as stored: encoded, with its expiry.
#[derive(Debug, Clone)]
pub struct Stored {
    pub bytes: Vec<u8>,
    /// Epoch ms; `None` = kept until deleted.
    pub expire_time: Option<i64>,
}

/// An input's changes, by key (`None` = deleted).
pub type Changes = BTreeMap<String, Option<Stored>>;

/// One input's changes, not committed yet. Reads see them.
#[derive(Debug, Default)]
pub struct Writes {
    changes: Changes,
}

impl Writes {
    pub fn clear(&mut self) {
        self.changes.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// `Some(None)`: deleted in this input; `None`: not touched.
    fn get(&self, key: &str) -> Option<Option<&Stored>> {
        self.changes.get(key).map(Option::as_ref)
    }
}

/// Why a commit didn't happen.
#[derive(Debug, Clone, PartialEq)]
pub enum CommitError {
    /// The event was committed before (another delivery got there first):
    /// nothing of this one is applied; its stored outputs stand.
    AlreadyApplied,
    /// A limit, or the backend, refused it: nothing is applied.
    Failed(String),
}

impl std::fmt::Display for CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommitError::AlreadyApplied => f.write_str("the event was already applied"),
            CommitError::Failed(e) => f.write_str(e),
        }
    }
}

impl From<CommitError> for String {
    fn from(e: CommitError) -> Self {
        e.to_string()
    }
}

impl From<String> for CommitError {
    fn from(e: String) -> Self {
        CommitError::Failed(e)
    }
}

/// Where a node's state lives: keys with encoded values (and expiry), and
/// the outbox of recent inputs' outputs. Synchronous, as the plugin
/// processes an event. Each backend enforces the common limits
/// (`max_keys`, `max_bytes`, `applied_window`) in [`commit`](Self::commit).
pub trait StateBackend: Send {
    /// Once at plugin start, before the first event: whatever the backend
    /// needs to be ready (SQLite: its tables are created on open, and expired
    /// keys swept).
    fn init(&mut self) -> Result<(), String>;

    /// A committed, unexpired value.
    fn get(&self, key: &str, now: i64) -> Result<Option<Vec<u8>>, String>;

    /// Committed, unexpired keys in `[from, to)`, in key order, at most `limit`.
    fn scan(
        &self,
        from: &str,
        to: &str,
        limit: usize,
        now: i64,
    ) -> Result<Vec<(String, Vec<u8>)>, String>;

    /// The outputs an earlier delivery of `event_id` committed (encoded).
    fn applied(&self, event_id: &str) -> Result<Option<Vec<u8>>, String>;

    /// Applies `changes` and records `outbox` (event id, encoded outputs) at
    /// once, or nothing: on a broken limit, or [`CommitError::AlreadyApplied`]
    /// if the event id is already recorded.
    fn commit(
        &mut self,
        changes: &Changes,
        outbox: Option<(&str, &[u8])>,
        now: i64,
    ) -> Result<(), CommitError>;

    /// The slot the next requests are about (a partitioned scene's, `SLOTS`;
    /// `None`: none named). Only the `server` backend keeps slots; the
    /// default ignores it.
    fn set_slot(&mut self, slot: Option<u32>) {
        let _ = slot;
    }

    /// Tests: the backend itself.
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any;
}

/// The node's state store.
pub struct Store {
    backend: Box<dyn StateBackend>,
    settings: StateSettings,
    /// Whether anything was read or changed since [`start_input`](Self::start_input).
    used: Cell<bool>,
}

impl Store {
    /// Opens (or creates) the local store; `path` is its file.
    pub fn open(path: &Path, settings: StateSettings) -> Result<Self, String> {
        Self::open_for(path, settings, None)
    }

    /// Opens the store `settings.backend` names: the local file at `path`,
    /// or `node` (the `server` and `database` backends: [`open_node`]).
    pub fn open_for(
        path: &Path,
        settings: StateSettings,
        node: Option<Arc<NodeStore>>,
    ) -> Result<Self, String> {
        let backend: Box<dyn StateBackend> = match (settings.backend, node) {
            (Backend::Local, _) => Box::new(sqlite::SqliteState::open(path, &settings)?),
            (_, Some(node)) => Box::new(node::NodeBackend::new(node, &settings)),
            (backend, None) => return Err(format!("state backend {backend:?}: no store given")),
        };
        Self::with_backend(backend, settings)
    }

    /// The slot the next input's requests are about (see
    /// [`StateBackend::set_slot`]).
    pub fn set_slot(&mut self, slot: Option<u32>) {
        self.backend.set_slot(slot);
    }

    /// An in-memory store (tests, template checks).
    pub fn memory(settings: StateSettings) -> Result<Self, String> {
        Self::with_backend(Box::new(sqlite::SqliteState::memory(&settings)?), settings)
    }

    fn with_backend(
        mut backend: Box<dyn StateBackend>,
        settings: StateSettings,
    ) -> Result<Self, String> {
        if let Some(problem) = settings.problems().into_iter().next() {
            return Err(problem);
        }
        backend.init()?;
        Ok(Self {
            backend,
            settings,
            used: Cell::new(false),
        })
    }

    /// A new input: [`used`](Self::used) starts over.
    pub fn start_input(&self) {
        self.used.set(false);
    }

    /// Whether the current input read or changed the state. One that did
    /// neither has nothing to commit: running it again is harmless.
    pub fn used(&self) -> bool {
        self.used.get()
    }

    /// A key's value: this input's change if it made one, else the stored one
    /// (unless expired).
    pub fn get(&self, writes: &Writes, key: &str) -> Result<Option<Value>, String> {
        self.used.set(true);
        let bytes = match writes.get(key) {
            Some(Some(stored)) => Some(stored.bytes.clone()),
            Some(None) => None,
            None => self.backend.get(key, now_ms())?,
        };
        bytes.map(|b| decode_value(&b)).transpose()
    }

    /// Committed keys in `[from, to)` (not expired), in key order, at most
    /// `limit` (at most 10 000 for the `server` and `database` backends):
    /// e.g. timers indexed by a zero-padded time.
    pub fn scan(&self, from: &str, to: &str, limit: usize) -> Result<Vec<(String, Value)>, String> {
        self.used.set(true);
        self.backend
            .scan(from, to, limit, now_ms())?
            .into_iter()
            .map(|(k, v)| Ok((k, decode_value(&v)?)))
            .collect()
    }

    /// Records a `store` in this input's changes. Checks the key and the
    /// value's size now (so the script's error names the call).
    pub fn put(
        &self,
        writes: &mut Writes,
        key: &str,
        value: Value,
        ttl_ms: Option<i64>,
    ) -> Result<(), String> {
        self.used.set(true);
        check_key(key)?;
        let bytes = value::into_field_value(value).encode_to_vec();
        if bytes.len() > self.settings.max_value_bytes {
            return Err(format!(
                "the value for {key:?} is {} bytes; the limit is {} (state.max_value_bytes)",
                bytes.len(),
                self.settings.max_value_bytes
            ));
        }
        let expire_time = ttl_ms.map(|ttl| now_ms() + ttl);
        writes
            .changes
            .insert(key.to_string(), Some(Stored { bytes, expire_time }));
        Ok(())
    }

    /// Records a `delete` in this input's changes.
    pub fn remove(&self, writes: &mut Writes, key: &str) -> Result<(), String> {
        self.used.set(true);
        check_key(key)?;
        writes.changes.insert(key.to_string(), None);
        Ok(())
    }

    /// The outputs an earlier delivery of `event_id` produced, if it was
    /// committed.
    pub fn applied(&self, event_id: &str) -> Result<Option<Vec<PluginPayload>>, String> {
        self.backend
            .applied(event_id)?
            .map(|blob| decode_outputs(&blob))
            .transpose()
    }

    /// Commits one input: its changes, and (with an event id) its outputs.
    /// Nothing is written if a limit would be broken, or if the event was
    /// already applied ([`CommitError::AlreadyApplied`]).
    pub fn commit(
        &mut self,
        writes: &Writes,
        event_id: Option<&str>,
        outputs: &[PluginPayload],
    ) -> Result<(), CommitError> {
        if writes.is_empty() && event_id.is_none() {
            return Ok(());
        }
        let blob = event_id.map(|_| encode_outputs(outputs));
        let outbox = event_id.zip(blob.as_deref());
        self.backend.commit(&writes.changes, outbox, now_ms())
    }

    /// Tests: the SQLite backend.
    #[cfg(test)]
    fn sqlite(&self) -> &sqlite::SqliteState {
        self.backend
            .as_any()
            .downcast_ref()
            .expect("a SQLite store")
    }
}

fn check_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(format!("a key must be 1 to {MAX_KEY_BYTES} bytes"));
    }
    Ok(())
}

fn decode_value(bytes: &[u8]) -> Result<Value, String> {
    let field =
        FieldValue::decode(bytes).map_err(|e| format!("state store: a corrupt value: {e}"))?;
    Ok(value::from_field_value(Some(&field)))
}

/// Outputs as `u32 LE length | PluginPayload` repeated.
fn encode_outputs(outputs: &[PluginPayload]) -> Vec<u8> {
    let mut out = vec![];
    for payload in outputs {
        let bytes = payload.encode_to_vec();
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&bytes);
    }
    out
}

fn decode_outputs(mut bytes: &[u8]) -> Result<Vec<PluginPayload>, String> {
    let corrupt = || "state store: corrupt outputs in the outbox".to_string();
    let mut outputs = vec![];
    while !bytes.is_empty() {
        let (len, rest) = bytes.split_first_chunk::<4>().ok_or_else(corrupt)?;
        let len = u32::from_le_bytes(*len) as usize;
        if rest.len() < len {
            return Err(corrupt());
        }
        let (payload, rest) = rest.split_at(len);
        outputs.push(PluginPayload::decode(payload).map_err(|_| corrupt())?);
        bytes = rest;
    }
    Ok(outputs)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `"10m"`, `"1h30m"`, `"500ms"`: whole numbers with `ms`, `s`, `m`, `h`, `d`.
pub fn parse_duration_ms(text: &str) -> Result<i64, String> {
    let invalid = || format!("{text:?} isn't a duration (e.g. 500ms, 10s, 5m, 1h30m, 1d)");
    let mut rest = text.trim();
    if rest.is_empty() {
        return Err(invalid());
    }
    let mut total: i64 = 0;
    while !rest.is_empty() {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let n: i64 = rest[..digits].parse().map_err(|_| invalid())?;
        rest = &rest[digits..];
        let unit = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
        let ms = match &rest[..unit] {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return Err(invalid()),
        };
        rest = &rest[unit..];
        total = n
            .checked_mul(ms)
            .and_then(|v| total.checked_add(v))
            .ok_or_else(invalid)?;
    }
    Ok(total)
}

/// The kit's handle for a node whose state isn't local (`None` for a local
/// one): `node_id` is the plugin's `--id`, `args` the database's TLS files.
pub fn open_node(
    settings: &StateSettings,
    node_id: &str,
    args: &StateArgs,
) -> Result<Option<Arc<NodeStore>>, String> {
    match settings.backend {
        Backend::Local => Ok(None),
        Backend::Server => Ok(Some(Arc::new(NodeStore::server(
            settings.applied_window,
            0,
        )))),
        Backend::Database => {
            let db = settings
                .database
                .as_ref()
                .ok_or("state.database: the database (backend database)")?;
            let credentials = args.credentials().map_err(|ps| ps.join("; "))?;
            NodeStore::database(db, &credentials, node_id).map(|s| Some(Arc::new(s)))
        }
    }
}

/// At start, for a node keeping its state in a database: a problem that
/// won't go away (a schema that's missing and may not be made, settings the
/// server refuses) stops the plugin; one that may (the server is down) is
/// only logged, and events wait for it.
pub async fn check_database(settings: &StateSettings, args: &StateArgs) -> Result<(), String> {
    let (Backend::Database, Some(db)) = (settings.backend, &settings.database) else {
        return Ok(());
    };
    let credentials = args.credentials().map_err(|ps| ps.join("; "))?;
    let check = flwrs_plugin_kit::state::node::preflight(db, &credentials);
    let problems = match tokio::time::timeout(std::time::Duration::from_secs(15), check).await {
        Ok(problems) => problems,
        Err(_) => {
            log::warn!("the state database didn't answer within 15 s; events wait for it");
            return Ok(());
        }
    };
    let mut fatal = vec![];
    for p in problems {
        if p.retryable {
            log::warn!("{}; events wait for it", p.message);
        } else {
            fatal.push(p.message);
        }
    }
    if fatal.is_empty() {
        Ok(())
    } else {
        Err(fatal.join("; "))
    }
}

/// The package tests' check, for every plugin on this store (the
/// accumulator, the presets): the launch-args schema at `path` has the
/// script transform's `state` setting and the kit's parts for it;
/// `FLWRS_UPDATE=1` writes them in.
pub fn check_schema_file(path: &Path) {
    let ours: serde_json::Value =
        serde_json::from_str(include_str!("../../schema/launch_args.json")).expect("JSON");
    let text = std::fs::read_to_string(path).expect("the schema");
    let schema: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    let mut expected = schema.clone();
    expected["properties"]["state"] = ours["properties"]["state"].clone();
    let expected = flwrs_plugin_kit::state::node::with_state_parts(&expected);
    if expected != schema {
        if std::env::var_os("FLWRS_UPDATE").is_some() {
            let text = serde_json::to_string_pretty(&expected).expect("JSON") + "\n";
            std::fs::write(path, text).expect("written");
        } else {
            panic!(
                "{}: the state setting differs from the script transform's (FLWRS_UPDATE=1 rewrites)",
                path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(settings: StateSettings) -> Store {
        Store::memory(settings).unwrap()
    }

    #[test]
    fn reads_see_this_inputs_writes_until_committed() {
        let mut s = store(StateSettings::default());
        let mut w = Writes::default();
        s.put(&mut w, "n", Value::I64(1), None).unwrap();
        assert_eq!(s.get(&w, "n").unwrap(), Some(Value::I64(1)));
        assert_eq!(s.get(&Writes::default(), "n").unwrap(), None);
        s.commit(&w, None, &[]).unwrap();
        assert_eq!(s.get(&Writes::default(), "n").unwrap(), Some(Value::I64(1)));
        let mut w = Writes::default();
        s.remove(&mut w, "n").unwrap();
        assert_eq!(s.get(&w, "n").unwrap(), None);
        s.commit(&w, None, &[]).unwrap();
        assert_eq!(s.get(&Writes::default(), "n").unwrap(), None);
    }

    #[test]
    fn keeps_types_and_expires() {
        let mut s = store(StateSettings::default());
        let mut w = Writes::default();
        // (nested objects come back with sorted keys, like payloads)
        let value = Value::Object(vec![
            ("big".into(), Value::U64(u64::MAX)),
            ("raw".into(), Value::Bytes(vec![0, 255])),
        ]);
        s.put(&mut w, "v", value.clone(), None).unwrap();
        s.put(&mut w, "gone", Value::Bool(true), Some(-1)).unwrap();
        s.commit(&w, None, &[]).unwrap();
        let none = Writes::default();
        assert_eq!(s.get(&none, "v").unwrap(), Some(value));
        assert_eq!(s.get(&none, "gone").unwrap(), None, "expired");
    }

    #[test]
    fn the_outbox_answers_redeliveries() {
        let mut s = store(StateSettings {
            applied_window: 2,
            ..Default::default()
        });
        let out = |n: i64| PluginPayload {
            fields: vec![flwrs_plugin::schema::payload::Field {
                key: "n".into(),
                value: Some(value::into_field_value(Value::I64(n))),
            }],
        };
        for (id, n) in [("e1", 1), ("e2", 2), ("e3", 3)] {
            s.commit(&Writes::default(), Some(id), &[out(n), out(n + 10)])
                .unwrap();
        }
        assert_eq!(s.applied("e3").unwrap(), Some(vec![out(3), out(13)]));
        assert_eq!(s.applied("e2").unwrap(), Some(vec![out(2), out(12)]));
        assert_eq!(s.applied("e1").unwrap(), None, "outside the window");
        assert_eq!(s.applied("e9").unwrap(), None);
    }

    #[test]
    fn limits_refuse_the_whole_input() {
        let mut s = store(StateSettings {
            max_keys: 2,
            max_value_bytes: 16,
            max_bytes: 1_000,
            ..Default::default()
        });
        let mut w = Writes::default();
        assert!(
            s.put(&mut w, "big", Value::String("x".repeat(64)), None)
                .unwrap_err()
                .contains("max_value_bytes")
        );
        assert!(s.put(&mut w, "", Value::Null, None).is_err());
        for k in ["a", "b", "c"] {
            s.put(&mut w, k, Value::I64(1), None).unwrap();
        }
        let e = s.commit(&w, Some("e1"), &[]).unwrap_err().to_string();
        assert!(e.contains("max_keys"), "{e}");
        // nothing of it was written
        assert_eq!(s.get(&Writes::default(), "a").unwrap(), None);
        assert_eq!(s.applied("e1").unwrap(), None);
        // replacing a key doesn't count twice
        let mut w = Writes::default();
        s.put(&mut w, "a", Value::I64(1), None).unwrap();
        s.commit(&w, None, &[]).unwrap();
        s.put(&mut w, "a", Value::I64(2), None).unwrap();
        s.put(&mut w, "b", Value::I64(2), None).unwrap();
        s.commit(&w, None, &[]).unwrap();
    }

    #[test]
    fn reopens_with_its_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let mut s = Store::open(&path, StateSettings::default()).unwrap();
        let mut w = Writes::default();
        s.put(&mut w, "a", Value::I64(1), None).unwrap();
        s.commit(&w, Some("e1"), &[]).unwrap();
        drop(s);
        let s = Store::open(&path, StateSettings::default()).unwrap();
        assert_eq!(s.sqlite().keys, 1);
        assert_eq!(s.get(&Writes::default(), "a").unwrap(), Some(Value::I64(1)));
        assert_eq!(s.applied("e1").unwrap(), Some(vec![]));
    }

    #[test]
    fn survives_a_process_that_never_closed_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let mut s = Store::open(&path, StateSettings::default()).unwrap();
        let mut w = Writes::default();
        s.put(&mut w, "a", Value::I64(7), None).unwrap();
        s.commit(&w, Some("e1"), &[]).unwrap();
        std::mem::forget(s); // like a kill: no close, no checkpoint
        let s = Store::open(&path, StateSettings::default()).unwrap();
        assert_eq!(s.get(&Writes::default(), "a").unwrap(), Some(Value::I64(7)));
    }

    fn big_output(n: u64) -> PluginPayload {
        PluginPayload {
            fields: vec![flwrs_plugin::schema::payload::Field {
                key: "blob".into(),
                value: Some(value::into_field_value(Value::Bytes(vec![n as u8; 2048]))),
            }],
        }
    }

    #[test]
    fn old_outbox_records_go_when_the_file_fills() {
        let dir = tempfile::tempdir().unwrap();
        let limit = 512 * 1024;
        let mut s = Store::open(
            &dir.path().join("state.db"),
            StateSettings {
                applied_window: 100_000, // only the size limit retires records
                max_file_bytes: limit,
                ..Default::default()
            },
        )
        .unwrap();
        for i in 0..2_000u64 {
            let mut w = Writes::default();
            s.put(&mut w, "count", Value::U64(i), None).unwrap();
            s.commit(&w, Some(&format!("e{i}")), &[big_output(i)])
                .unwrap();
            assert!(
                s.sqlite().file_bytes() <= limit,
                "{} > {limit} after {i}",
                s.sqlite().file_bytes()
            );
        }
        // the newest records are there, the oldest went; the keys stayed
        assert!(s.applied("e1999").unwrap().is_some());
        assert!(s.applied("e0").unwrap().is_none());
        assert_eq!(
            s.get(&Writes::default(), "count").unwrap(),
            Some(Value::U64(1999))
        );
        assert!(!s.sqlite().full);
    }

    #[test]
    fn the_nodes_own_keys_are_never_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::open(
            &dir.path().join("state.db"),
            StateSettings {
                max_file_bytes: 256 * 1024,
                ..Default::default()
            },
        )
        .unwrap();
        let mut refused = None;
        for i in 0..200 {
            let mut w = Writes::default();
            s.put(
                &mut w,
                &format!("k{i}"),
                Value::Bytes(vec![1; 8 * 1024]),
                None,
            )
            .unwrap();
            if let Err(e) = s.commit(&w, None, &[]) {
                refused = Some((i, e.to_string()));
                break;
            }
        }
        let (i, e) = refused.expect("the limit is reached");
        assert!(e.contains("state.max_file_bytes"), "{e}");
        assert!(
            s.get(&Writes::default(), "k0").unwrap().is_some(),
            "keys are kept"
        );
        // deleting keys still works, and makes room again
        for k in 0..i {
            let mut w = Writes::default();
            s.remove(&mut w, &format!("k{k}")).unwrap();
            s.commit(&w, None, &[]).unwrap();
        }
        let mut w = Writes::default();
        s.put(&mut w, "again", Value::Bytes(vec![1; 8 * 1024]), None)
            .unwrap();
        s.commit(&w, None, &[]).unwrap();
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration_ms("10m").unwrap(), 600_000);
        assert_eq!(parse_duration_ms("1h30m").unwrap(), 5_400_000);
        assert!(parse_duration_ms("soon").is_err());
        assert!(parse_duration_ms("").is_err());
    }
}
