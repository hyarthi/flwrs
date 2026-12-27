//! Where a KV or object store watch is: the last revision (stream sequence)
//! whose events the hub confirmed, kept where `state.backend` says: a file
//! in the node folder (`.flwrs-nats-source.json`, `local`) or the node's
//! state (the kit's [`NodeStore`]: `server`, `database`; key
//! [`KEY`]). Read when the first watch starts (a node store answers only
//! once the hub accepted the plugin), written at most once a second while
//! it moves and when a watch ends. Kept for one bucket and key filter (its
//! basis): other settings start over.

use flwrs_plugin_kit::state::node::NodeStore;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The file, in the node folder.
pub const FILE: &str = ".flwrs-nats-source.json";

/// The node store's key of the place.
pub const KEY: &str = "checkpoint";

/// How often a moving place is written, at most.
pub const EVERY: Duration = Duration::from_secs(1);

#[derive(Debug, Serialize, Deserialize)]
struct Stored {
    basis: String,
    sequence: u64,
}

/// Where the place is kept.
#[derive(Clone)]
pub enum Store {
    /// A file in the node folder ([`FILE`]).
    File(PathBuf),
    /// The node's state, on the server or in a database.
    Node(Arc<NodeStore>),
}

struct State {
    /// Whether the store was read.
    loaded: bool,
    /// The last confirmed sequence.
    sequence: Option<u64>,
    /// What the store holds.
    written: Option<u64>,
    last_write: Option<Instant>,
}

pub struct Checkpoint {
    store: Option<Store>,
    basis: String,
    state: Mutex<State>,
}

impl Checkpoint {
    /// The place in `store` for `basis` (what is watched); one kept for
    /// another basis is ignored. Nothing is read yet ([`load`](Self::load)).
    pub fn open(store: Store, basis: String) -> Checkpoint {
        Checkpoint {
            store: Some(store),
            basis,
            state: Mutex::new(State {
                loaded: false,
                sequence: None,
                written: None,
                last_write: None,
            }),
        }
    }

    /// Nothing kept (core and JetStream: the server keeps the place).
    pub fn none() -> Checkpoint {
        Checkpoint {
            store: None,
            basis: String::new(),
            state: Mutex::new(State {
                loaded: true,
                sequence: None,
                written: None,
                last_write: None,
            }),
        }
    }

    /// The place: read from the store the first time (a node store that
    /// doesn't answer is an error: the watch is tried again), then this
    /// run's own.
    pub fn load(&self) -> Result<Option<u64>, String> {
        if self.state.lock().loaded {
            return Ok(self.place());
        }
        let text = match &self.store {
            None => None,
            Some(Store::File(path)) => std::fs::read(path).ok(),
            Some(Store::Node(node)) => node
                .load(KEY)
                .map_err(|e| format!("the watch's place ({}): {}", node.describe(), e.message))?,
        };
        let stored = text
            .and_then(|t| serde_json::from_slice::<Stored>(&t).ok())
            .filter(|s| s.basis == self.basis)
            .map(|s| s.sequence);
        let mut state = self.state.lock();
        if !state.loaded {
            state.loaded = true;
            state.sequence = stored;
            state.written = stored;
        }
        Ok(state.sequence)
    }

    /// The place as this process knows it (nothing read yet: none).
    pub fn place(&self) -> Option<u64> {
        self.state.lock().sequence
    }

    /// `sequence`'s events are confirmed: written if the last write is
    /// [`EVERY`] ago.
    pub fn confirm(&self, sequence: u64) -> Result<(), String> {
        let due = {
            let mut state = self.state.lock();
            state.sequence = Some(sequence);
            state.last_write.is_none_or(|t| t.elapsed() >= EVERY)
        };
        match due {
            true => self.flush(),
            false => Ok(()),
        }
    }

    /// Writes the place, if it moved. A file that can't be written is a
    /// warning (the place is kept in memory); a node store's refusal is an
    /// error (e.g. another owner took the node over).
    pub fn flush(&self) -> Result<(), String> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let sequence = {
            let state = self.state.lock();
            match state.sequence {
                Some(s) if state.written != Some(s) => s,
                _ => return Ok(()),
            }
        };
        let stored = serde_json::to_vec(&Stored {
            basis: self.basis.clone(),
            sequence,
        })
        .expect("plain data");
        let written = match store {
            Store::File(path) => {
                let tmp = path.with_extension("tmp");
                let written = std::fs::write(&tmp, stored)
                    .and_then(|()| std::fs::rename(&tmp, path))
                    .map_err(|e| e.to_string());
                if let Err(e) = &written {
                    log::warn!("the checkpoint {}: {e}", path.display());
                }
                written.is_ok()
            }
            Store::Node(node) => {
                node.save(vec![(KEY.into(), Some(stored))]).map_err(|e| {
                    format!("the watch's place ({}): {}", node.describe(), e.message)
                })?;
                true
            }
        };
        if written {
            let mut state = self.state.lock();
            state.written = Some(sequence);
            state.last_write = Some(Instant::now());
        }
        Ok(())
    }
}

impl Drop for Checkpoint {
    /// A file is written as the plugin stops; a node store isn't (it may
    /// need the runtime, which is going away): runs and the plugin's
    /// `drain` write it before.
    fn drop(&mut self) {
        if matches!(self.store, Some(Store::File(_))) {
            let _ = self.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_for_its_basis() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let file = || Store::File(path.clone());
        let c = Checkpoint::open(file(), "kv:a".into());
        assert_eq!(c.load().unwrap(), None);
        c.confirm(3).unwrap();
        c.confirm(4).unwrap();
        drop(c);
        assert_eq!(
            Checkpoint::open(file(), "kv:a".into()).load().unwrap(),
            Some(4)
        );
        assert_eq!(
            Checkpoint::open(file(), "kv:b".into()).load().unwrap(),
            None
        );
    }

    /// The place in the node's own tables, on every database the test
    /// variables name: kept for its basis, and seen by the next process.
    #[tokio::test(flavor = "multi_thread")]
    async fn kept_in_a_database() {
        use flwrs_plugin_kit::sql::testing::test_name;
        use flwrs_plugin_kit::sql::{ConnectionConfig, Credentials, mysql, postgres};
        use flwrs_plugin_kit::state::node::DatabaseConfig;
        let mut servers = vec![];
        if let Some(pg) = postgres::test_config() {
            let schema = test_name();
            let cleanup = postgres::drop_later(&pg, &schema);
            servers.push((ConnectionConfig::Postgres(pg), schema, vec![cleanup]));
        }
        for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
            let Ok(url) = std::env::var(var) else {
                continue;
            };
            let (my, db) = mysql::test_database(&url).await;
            let schema = test_name();
            let cleanup = mysql::drop_later(&url, &schema);
            servers.push((ConnectionConfig::Mysql(my), schema, vec![cleanup, db]));
        }
        for (connection, schema, _cleanup) in servers {
            let config = DatabaseConfig {
                connection,
                schema,
                create_schema: true,
                name: None,
            };
            let node = || {
                Store::Node(Arc::new(
                    NodeStore::database(&config, &Credentials::default(), "node").unwrap(),
                ))
            };
            let c = Checkpoint::open(node(), "kv:a".into());
            assert_eq!(c.load().unwrap(), None);
            c.confirm(7).unwrap();
            // Within a second of the last write: kept in memory, until a
            // flush.
            c.confirm(9).unwrap();
            assert_eq!(
                Checkpoint::open(node(), "kv:a".into()).load().unwrap(),
                Some(7)
            );
            c.flush().unwrap();
            drop(c);
            assert_eq!(
                Checkpoint::open(node(), "kv:a".into()).load().unwrap(),
                Some(9)
            );
            assert_eq!(
                Checkpoint::open(node(), "kv:b".into()).load().unwrap(),
                None
            );
        }
    }
}
