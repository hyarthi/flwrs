//! What the source has sent and the hub confirmed: the cursor (emit new) or
//! each row's content hash by key (emit changes), in a SQLite file in the
//! node's folder, kept across restarts. Settings that change what the rows
//! mean (the query, the emit mode, the cursor or key columns) start it over.

use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value as Json;
use std::path::Path;

/// The state file's name (in the node's folder).
pub const FILE: &str = ".flwrs-sql-source.db";

pub struct State {
    conn: Mutex<Connection>,
}

impl State {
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
        Ok((
            State {
                conn: Mutex::new(conn),
            },
            reset,
        ))
    }

    pub fn cursor(&self) -> Result<Option<Json>, String> {
        let text: Option<String> = self
            .conn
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
        self.conn
            .lock()
            .query_row("SELECT hash FROM seen WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())
    }

    /// Notes what was confirmed: the cursor, and rows' hashes.
    pub fn save(&self, cursor: Option<&Json>, seen: &[(String, Vec<u8>)]) -> Result<(), String> {
        let mut conn = self.conn.lock();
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
