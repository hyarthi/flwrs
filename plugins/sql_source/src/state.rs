//! What the source has sent and the hub confirmed: the cursor (emit new) or
//! each row's content hash by key (emit changes), kept across restarts: in a
//! SQLite file in the node's folder (`state.backend` local), by the server
//! or in the node's own tables in a database (the kit's node state; keys
//! `m/basis`, `m/cursor`, `s/<row key>`). Settings that change what the
//! rows mean (the query, the emit mode, the cursor or key columns) start it
//! over.
//!
//! A node filtering its rows by slot (several hosts, each its slots' share)
//! keeps a cursor per slot (`m/cursor/<slot>`, falling back to `m/cursor`),
//! and asks the node store about each slot's keys in that slot, so a slot's
//! progress moves with it.

use flwrs_plugin_kit::state::node::{NodeError, NodeStore};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value as Json;
use std::collections::BTreeMap;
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

/// A key's new value (`None`: removed).
type Change = (String, Option<Vec<u8>>);

/// Where a cursor is kept: the node's, or a slot's.
fn cursor_name(slot: Option<u32>) -> String {
    match slot {
        Some(slot) => format!("{CURSOR}/{slot}"),
        None => CURSOR.to_string(),
    }
}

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

    /// The node store for requests about `slot` (none: the node's), once
    /// its basis is this one's (a different one: what it kept is dropped).
    fn store(&self, slot: Option<u32>) -> Result<Option<NodeStore>, String> {
        let State::Node {
            store,
            basis,
            checked,
        } = self
        else {
            return Ok(None);
        };
        let store = match slot {
            Some(slot) => store.in_slot(slot),
            None => NodeStore::clone(store),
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
                changes.extend(
                    store
                        .load_prefix(&format!("{CURSOR}/"))
                        .map_err(node_err)?
                        .into_iter()
                        .map(|(k, _)| (k, None)),
                );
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

    /// The cursor (`slot`: that slot's, else the node's).
    pub fn cursor(&self, slot: Option<u32>) -> Result<Option<Json>, String> {
        let names: Vec<String> = match slot {
            Some(slot) => vec![cursor_name(Some(slot)), CURSOR.to_string()],
            None => vec![CURSOR.to_string()],
        };
        for name in names {
            let text = if let Some(store) = self.store(slot)? {
                store
                    .load(&name)
                    .map_err(node_err)?
                    .map(|t| String::from_utf8_lossy(&t).into_owned())
            } else {
                self.conn()
                    .lock()
                    .query_row(
                        "SELECT value FROM meta WHERE name = ?1",
                        params![name.trim_start_matches("m/")],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?
            };
            if let Some(text) = text {
                return serde_json::from_str(&text)
                    .map(Some)
                    .map_err(|e| e.to_string());
            }
        }
        Ok(None)
    }

    pub fn hash(&self, slot: Option<u32>, key: &str) -> Result<Option<Vec<u8>>, String> {
        if let Some(store) = self.store(slot)? {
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

    /// Notes what was confirmed: the cursors (by slot, or the node's), and
    /// rows' hashes (by slot).
    pub fn save(
        &self,
        cursors: &BTreeMap<Option<u32>, Json>,
        seen: &[(Option<u32>, String, Vec<u8>)],
    ) -> Result<(), String> {
        if matches!(self, State::Node { .. }) {
            let mut by_slot: BTreeMap<Option<u32>, Vec<Change>> = BTreeMap::new();
            for (slot, k, h) in seen {
                by_slot
                    .entry(*slot)
                    .or_default()
                    .push((format!("{SEEN}{k}"), Some(h.clone())));
            }
            for (slot, c) in cursors {
                by_slot
                    .entry(*slot)
                    .or_default()
                    .push((cursor_name(*slot), Some(c.to_string().into_bytes())));
            }
            for (slot, changes) in by_slot {
                let store = self.store(slot)?.expect("a node store");
                store.save(changes).map_err(node_err)?;
            }
            return Ok(());
        }
        let mut conn = self.conn().lock();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        for (slot, c) in cursors {
            tx.execute(
                "INSERT INTO meta (name, value) VALUES (?1, ?2)
                 ON CONFLICT (name) DO UPDATE SET value = excluded.value",
                params![cursor_name(*slot).trim_start_matches("m/"), c.to_string()],
            )
            .map_err(|e| e.to_string())?;
        }
        for (_, key, hash) in seen {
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
        assert_eq!(s.cursor(None).unwrap(), None);
        s.save(
            &[(None, Json::from(5))].into(),
            &[(None, "k".into(), vec![1])],
        )
        .unwrap();
        drop(s);
        let (s, reset) = State::open(&path, "a").unwrap();
        assert!(!reset);
        assert_eq!(s.cursor(None).unwrap(), Some(Json::from(5)));
        assert_eq!(s.hash(None, "k").unwrap(), Some(vec![1]));
        // A slot's cursor: the node's until it has its own.
        assert_eq!(s.cursor(Some(3)).unwrap(), Some(Json::from(5)));
        s.save(&[(Some(3), Json::from(9))].into(), &[]).unwrap();
        assert_eq!(s.cursor(Some(3)).unwrap(), Some(Json::from(9)));
        assert_eq!(s.cursor(None).unwrap(), Some(Json::from(5)));
        drop(s);
        let (s, reset) = State::open(&path, "b").unwrap();
        assert!(reset);
        assert_eq!(s.cursor(None).unwrap(), None);
        assert_eq!(s.hash(None, "k").unwrap(), None);
    }
}
