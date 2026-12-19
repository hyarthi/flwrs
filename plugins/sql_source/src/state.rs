//! What the source has sent and the hub confirmed: the cursor (emit new) or
//! each row's content hash by key (emit changes), kept across restarts: in a
//! SQLite file in the node's folder (`state.backend` local), by the server
//! or in the node's own tables in a database (the kit's node state; keys
//! `m/basis`, `m/cursor`, `s/<row key>`). Settings that change what the
//! rows mean (the query, the emit mode, the cursor or key columns) start it
//! over.

use flwrs_plugin_kit::state::node::{NodeError, NodeStore};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value as Json;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The state file's name (in the node's folder).
pub const FILE: &str = ".flwrs-sql-source.db";

pub enum State {
    Local(Mutex<Connection>),
    /// The node's store, checked against `basis` at its first use (the
    /// server's is there only once the hub accepted the plugin).
    Node {
        store: Arc<NodeStore>,
        basis: String,
        checked: AtomicBool,
    },
}

const BASIS: &str = "m/basis";
const CURSOR: &str = "m/cursor";
const SEEN: &str = "s/";

fn node_err(e: NodeError) -> String {
    format!("the state store: {}", e.message)
}

impl State {
    /// The node's store (`server`, `database`).
    pub fn node(store: Arc<NodeStore>, basis: &str) -> State {
        State::Node {
            store,
            basis: basis.to_string(),
            checked: AtomicBool::new(false),
        }
    }

    /// The node store, once its basis is this one's (a different one: what
    /// it kept is dropped).
    fn store(&self) -> Result<Option<&NodeStore>, String> {
        let State::Node {
            store,
            basis,
            checked,
        } = self
        else {
            return Ok(None);
        };
        if !checked.load(Ordering::Acquire) {
            let old = store.load(BASIS).map_err(node_err)?;
            if old.as_deref() != Some(basis.as_bytes()) {
                if old.is_some() {
                    log::warn!("the query or what it emits changed: starting over");
                }
                let mut changes: Vec<(String, Option<Vec<u8>>)> = store
                    .load_prefix(SEEN)
                    .map_err(node_err)?
                    .into_iter()
                    .map(|(k, _)| (k, None))
                    .collect();
                changes.push((CURSOR.into(), None));
                changes.push((BASIS.into(), Some(basis.as_bytes().to_vec())));
                store.save(changes).map_err(node_err)?;
            }
            checked.store(true, Ordering::Release);
        }
        Ok(Some(store))
    }

    /// Opens (or makes) the file; `basis` names what the state is about,
    /// and a different one starts over. Answers whether it did.
    pub fn open(path: &Path, basis: &str) -> Result<(State, bool), String> {
        let conn = Connection::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS meta (name TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS seen (key TEXT PRIMARY KEY, hash BLOB NOT NULL) WITHOUT ROWID;",
        )
        .map_err(|e| e.to_string())?;
        let old: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE name = 'basis'", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())?;
        let reset = old.as_deref().is_some_and(|o| o != basis);
        if old.as_deref() != Some(basis) {
            conn.execute_batch("DELETE FROM meta; DELETE FROM seen;")
                .map_err(|e| e.to_string())?;
            conn.execute(
                "INSERT INTO meta (name, value) VALUES ('basis', ?1)",
                params![basis],
            )
            .map_err(|e| e.to_string())?;
        }
        Ok((State::Local(Mutex::new(conn)), reset))
    }

    fn conn(&self) -> &Mutex<Connection> {
        match self {
            State::Local(conn) => conn,
            State::Node { .. } => unreachable!("a node store has no connection"),
        }
    }

    pub fn cursor(&self) -> Result<Option<Json>, String> {
        if let Some(store) = self.store()? {
            return store
                .load(CURSOR)
                .map_err(node_err)?
                .map(|t| serde_json::from_slice(&t).map_err(|e| e.to_string()))
                .transpose();
        }
        let text: Option<String> = self
            .conn()
            .lock()
            .query_row("SELECT value FROM meta WHERE name = 'cursor'", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())?;
        text.map(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
            .transpose()
    }

    pub fn hash(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        if let Some(store) = self.store()? {
            return store.load(&format!("{SEEN}{key}")).map_err(node_err);
        }
        self.conn()
            .lock()
            .query_row("SELECT hash FROM seen WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())
    }

    /// Notes what was confirmed: the cursor, and rows' hashes.
    pub fn save(&self, cursor: Option<&Json>, seen: &[(String, Vec<u8>)]) -> Result<(), String> {
        if let Some(store) = self.store()? {
            let mut changes: Vec<(String, Option<Vec<u8>>)> = seen
                .iter()
                .map(|(k, h)| (format!("{SEEN}{k}"), Some(h.clone())))
                .collect();
            if let Some(c) = cursor {
                changes.push((CURSOR.into(), Some(c.to_string().into_bytes())));
            }
            return store.save(changes).map_err(node_err);
        }
        let mut conn = self.conn().lock();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        if let Some(c) = cursor {
            tx.execute(
                "INSERT INTO meta (name, value) VALUES ('cursor', ?1)
                 ON CONFLICT (name) DO UPDATE SET value = excluded.value",
                params![c.to_string()],
            )
            .map_err(|e| e.to_string())?;
        }
        for (key, hash) in seen {
            tx.execute(
                "INSERT INTO seen (key, hash) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET hash = excluded.hash",
                params![key, hash],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_and_started_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let (s, reset) = State::open(&path, "a").unwrap();
        assert!(!reset);
        assert_eq!(s.cursor().unwrap(), None);
        s.save(Some(&Json::from(5)), &[("k".into(), vec![1])])
            .unwrap();
        drop(s);
        let (s, reset) = State::open(&path, "a").unwrap();
        assert!(!reset);
        assert_eq!(s.cursor().unwrap(), Some(Json::from(5)));
        assert_eq!(s.hash("k").unwrap(), Some(vec![1]));
        drop(s);
        let (s, reset) = State::open(&path, "b").unwrap();
        assert!(reset);
        assert_eq!(s.cursor().unwrap(), None);
        assert_eq!(s.hash("k").unwrap(), None);
    }
}
