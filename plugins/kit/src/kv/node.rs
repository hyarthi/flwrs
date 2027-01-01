//! The kv backends on a node's own state (feature `kv-node`): `server` (kept
//! by the hub) and `database` (the node's own tables in PostgreSQL or MySQL
//! / MariaDB), both through the kit's [`NodeStore`]. Unlike Redis, these
//! keys are the node's alone: nodes can't share them.
//!
//! A batch reads the keys its steps name, runs the steps in memory with the
//! SQLite backend's rules, and commits the changed keys with its results
//! (under the idempotency key, as the commit's outbox record) at once: a
//! redelivery within the window gets the stored results and changes nothing.
//! The node's state is fenced (`database`) or kept by the hub (`server`),
//! so a previous owner can't write after a move.
//!
//! Stored keys are `<namespace>/<key>`; values carry their expiry (8 bytes,
//! big-endian ms, 0 = none) before the bytes, so `incr` keeps it.

use super::{KvBackend, KvError, Number, Op, Step, StepResult, When, stored};
use crate::state::node::{NodeError, NodeStore, block};
use crate::state::{Commit, Committed, Limits, Rules};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Idempotency records kept at most (the window's age decides first).
pub const OUTBOX_WINDOW: u64 = 1_000_000;

pub struct NodeKv {
    base: Arc<NodeStore>,
    /// `base`, or its view of the current batch's slot.
    store: Arc<NodeStore>,
}

impl NodeKv {
    pub fn new(store: Arc<NodeStore>) -> Self {
        Self {
            base: store.clone(),
            store,
        }
    }
}

fn error(e: NodeError) -> KvError {
    KvError {
        message: e.message,
        retryable: e.retryable,
    }
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// A value with its expiry, as stored.
type Entry = (Vec<u8>, Option<i64>);

fn encode(value: &[u8], expire: Option<i64>) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + value.len());
    out.extend_from_slice(&expire.unwrap_or(0).to_be_bytes());
    out.extend_from_slice(value);
    out
}

fn decode(bytes: &[u8]) -> Option<Entry> {
    let (head, value) = bytes.split_first_chunk::<8>()?;
    let expire = i64::from_be_bytes(*head);
    Some((value.to_vec(), (expire != 0).then_some(expire)))
}

/// The steps on `values` (each step's key: its live value, or none), with
/// the SQLite backend's rules; the keys changed (`None`: deleted).
pub(crate) fn run(
    values: &mut HashMap<String, Option<Entry>>,
    steps: &[Step],
    now: i64,
) -> (Vec<StepResult>, HashMap<String, Option<Entry>>) {
    let mut changed = HashMap::new();
    let mut results = Vec::with_capacity(steps.len());
    for step in steps {
        let key = step.key.as_str();
        let current = values.get(key).cloned().flatten();
        let mut put = |entry: Option<Entry>| {
            values.insert(key.to_string(), entry.clone());
            changed.insert(key.to_string(), entry);
        };
        let result = match &step.op {
            Op::Get { required } => match current {
                Some((v, _)) => StepResult::Value(Some(v)),
                None if *required => StepResult::Stopped(format!("{key}: missing")),
                None => StepResult::Value(None),
            },
            Op::Set { value, ttl, when } => {
                let there = current.is_some();
                let write = match when {
                    When::Always => true,
                    When::IfAbsent => !there,
                    When::IfPresent => there,
                };
                if write {
                    put(Some((value.clone(), ttl.map(|t| now + ms(t)))));
                }
                StepResult::Done(write)
            }
            Op::Delete => {
                let there = current.is_some();
                if there {
                    put(None);
                }
                StepResult::Done(there)
            }
            Op::Exists => StepResult::Done(current.is_some()),
            Op::Incr { by, ttl } => {
                let (old, expire) = match &current {
                    None => (
                        Some(match by {
                            Number::Int(_) => Number::Int(0),
                            Number::Float(_) => Number::Float(0.0),
                        }),
                        ttl.map(|t| now + ms(t)),
                    ),
                    Some((v, expire)) => (
                        std::str::from_utf8(v).ok().and_then(|t| by.parse_like(t)),
                        *expire,
                    ),
                };
                let new = match (old, by) {
                    (Some(Number::Int(a)), Number::Int(b)) => a.checked_add(*b).map(Number::Int),
                    (Some(Number::Float(a)), Number::Float(b)) => Some(Number::Float(a + b))
                        .filter(|n| matches!(n, Number::Float(f) if f.is_finite())),
                    _ => None,
                };
                match new {
                    Some(n) => {
                        put(Some((n.text().into_bytes(), expire)));
                        StepResult::Number(n)
                    }
                    None if old.is_none() => StepResult::Stopped(format!(
                        "{key}: not {}",
                        match by {
                            Number::Int(_) => "an integer",
                            Number::Float(_) => "a number",
                        }
                    )),
                    None => StepResult::Stopped(format!("{key}: the number would overflow")),
                }
            }
        };
        let stop = matches!(result, StepResult::Stopped(_));
        results.push(result);
        if stop {
            break;
        }
    }
    (results, changed)
}

impl KvBackend for NodeKv {
    fn describe(&self) -> String {
        self.store.describe()
    }

    fn apply(
        &mut self,
        namespace: &str,
        idempotency_key: Option<&str>,
        window: Duration,
        steps: &[Step],
    ) -> Result<Vec<StepResult>, KvError> {
        let now = now_ms();
        let stored_key = |key: &str| format!("{namespace}/{key}");
        let outbox_id = idempotency_key
            .filter(|_| !window.is_zero())
            .map(|id| format!("{namespace}/{id}"));
        let oldest = now.saturating_sub(ms(window));
        if let Some(id) = &outbox_id
            && let Some(done) = block(self.store.outbox(id, oldest)).map_err(error)?
        {
            return stored_results(&done);
        }
        let mut keys: Vec<String> = steps.iter().map(|s| stored_key(&s.key)).collect();
        keys.sort();
        keys.dedup();
        let found = block(self.store.get(&keys, now)).map_err(error)?;
        let prefix = format!("{namespace}/");
        let mut values: HashMap<String, Option<Entry>> =
            steps.iter().map(|s| (s.key.clone(), None)).collect();
        for (key, bytes) in found {
            let key = key.strip_prefix(&prefix).unwrap_or(&key).to_string();
            let entry = decode(&bytes)
                .ok_or_else(|| KvError::refused(format!("{key}: a stored value unreadable")))?;
            values.insert(key, Some(entry));
        }
        let (results, changed) = run(&mut values, steps, now);
        let commit = Commit {
            changes: changed
                .into_iter()
                .map(|(k, v)| (stored_key(&k), v.map(|(b, e)| (encode(&b, e), e))))
                .collect(),
            outbox: outbox_id.map(|id| (id, stored::encode(&results).into_bytes())),
        };
        let rules = Rules {
            limits: Limits {
                max_keys: u64::MAX,
                max_bytes: u64::MAX,
            },
            outbox_window: OUTBOX_WINDOW,
            outbox_oldest: oldest,
        };
        match block(self.store.commit(&commit, &rules, now)).map_err(error)? {
            Committed::Applied(_) => Ok(results),
            Committed::AlreadyApplied(done) => stored_results(&done),
            Committed::Refused(broken) => Err(KvError::refused(
                broken.message("[plugins] state_max_keys", "[plugins] state_max_bytes"),
            )),
            Committed::Fenced { theirs } => Err(KvError::retryable(format!(
                "the node's state is owned at epoch {theirs} now"
            ))),
        }
    }

    fn set_slot(&mut self, slot: Option<u32>) {
        self.store = match slot {
            Some(slot) => Arc::new(self.base.in_slot(slot)),
            None => self.base.clone(),
        };
    }

    fn health(&mut self) -> Result<(), KvError> {
        block(self.store.get(&[], now_ms()))
            .map_err(error)
            .map(|_| ())
    }
}

fn stored_results(done: &[u8]) -> Result<Vec<StepResult>, KvError> {
    std::str::from_utf8(done)
        .ok()
        .and_then(stored::decode)
        .ok_or_else(|| KvError::refused("an event's stored results unreadable"))
}

#[cfg(all(test, feature = "node-state-postgres", feature = "node-state-mysql"))]
mod tests {
    use super::*;
    use crate::sql::ConnectionConfig;
    use crate::sql::testing::{Cleanup, test_name};
    use crate::state::node::DatabaseConfig;

    /// The kv conformance suite on a node's own tables, on every database
    /// the test variables name.
    #[tokio::test(flavor = "multi_thread")]
    async fn conformance_on_databases() {
        let mut servers: Vec<(ConnectionConfig, String, Vec<Cleanup>)> = vec![];
        if let Some(pg) = crate::sql::postgres::test_config() {
            let schema = test_name();
            let cleanup = crate::sql::postgres::drop_later(&pg, &schema);
            servers.push((ConnectionConfig::Postgres(pg), schema, vec![cleanup]));
        }
        for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
            let Ok(url) = std::env::var(var) else {
                continue;
            };
            let (my, db) = crate::sql::mysql::test_database(&url).await;
            let schema = test_name();
            let cleanup = crate::sql::mysql::drop_later(&url, &schema);
            servers.push((ConnectionConfig::Mysql(my), schema, vec![cleanup, db]));
        }
        for (connection, schema, _cleanup) in servers {
            let config = DatabaseConfig {
                connection,
                schema,
                create_schema: true,
                name: None,
            };
            let store = NodeStore::database(&config, &Default::default(), "kv-node").unwrap();
            let mut kv = NodeKv::new(Arc::new(store));
            tokio::task::spawn_blocking(move || crate::kv::conformance::run(&mut kv, "test"))
                .await
                .unwrap();
        }
    }
}

/// The kv plugin's `backend` variants for these backends (its launch-args
/// schema's `oneOf` entries).
pub fn schema_variants() -> Vec<serde_json::Value> {
    use serde_json::json;
    let mut database = crate::state::node::database_schema();
    database["title"] = json!("Database");
    database["description"] = json!(
        "The node's own tables in a PostgreSQL or MySQL / MariaDB database (its password is database_password; the TLS files are tls_ca, tls_cert and tls_key). Only this node uses them."
    );
    database["properties"]["type"] = json!({"const": "database"});
    database["required"] = json!(["type", "connection", "schema"]);
    vec![
        json!({
            "title": "Server",
            "type": "object",
            "description": "Kept by the server: the node's own keys, moving with its scene (each event a round trip through the hub).",
            "additionalProperties": false,
            "required": ["type"],
            "properties": {"type": {"const": "server"}}
        }),
        database,
    ]
}
