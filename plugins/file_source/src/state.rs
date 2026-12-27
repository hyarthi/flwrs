//! What the source has read: per file its size, modify time, first bytes
//! (to tell a file that grew from one that was replaced), and how far it
//! got (bytes for lines, records for records). Kept across restarts: in a
//! SQLite file in the node's folder (`state.backend` local), by the server
//! or in the node's own tables in a database (the kit's node state; keys
//! `f/<file key>`). A node splitting its files by slot asks the node store
//! about each file in its slot (`State::at`), so a slot's files' progress
//! moves with it.

use flwrs_plugin_kit::state::node::NodeStore;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// The state file's name (in the node's folder; listings skip `.flwrs-*`).
pub const FILE: &str = ".flwrs-file-source.db";

/// How many first bytes are kept.
pub const PREFIX_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Read to its end.
    Done,
    /// Couldn't be read (on_error); tried again once it changes.
    Failed,
    /// Read up to `position` (confirmed); resumed from there.
    Partial,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Partial => "partial",
        }
    }

    fn parse(s: &str) -> Status {
        match s {
            "done" => Status::Done,
            "failed" => Status::Failed,
            _ => Status::Partial,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileState {
    pub size: u64,
    pub modify_time: Option<i64>,
    pub prefix: Vec<u8>,
    pub status: Status,
    /// Bytes (lines) or records (records) confirmed.
    pub position: u64,
    /// Lines confirmed (lines).
    pub line: u64,
}

pub enum State {
    Local(Mutex<Connection>),
    /// The node's store, and the slot the next requests are about (`None`:
    /// the node's).
    Node(Arc<NodeStore>, Mutex<Option<u32>>),
}

/// The node store's key of a file.
const KEY: &str = "f/";

/// A file's state as the node store keeps it: size, modify time (+ whether
/// set), status, position, line, then the prefix.
fn encode(s: &FileState) -> Vec<u8> {
    let mut out = Vec::with_capacity(34 + s.prefix.len());
    out.extend_from_slice(&s.size.to_be_bytes());
    out.push(u8::from(s.modify_time.is_some()));
    out.extend_from_slice(&s.modify_time.unwrap_or(0).to_be_bytes());
    out.push(match s.status {
        Status::Done => 0,
        Status::Failed => 1,
        Status::Partial => 2,
    });
    out.extend_from_slice(&s.position.to_be_bytes());
    out.extend_from_slice(&s.line.to_be_bytes());
    out.extend_from_slice(&s.prefix);
    out
}

fn decode(b: &[u8]) -> Result<FileState, String> {
    let bad = || "the state store: a file's state unreadable".to_string();
    if b.len() < 34 {
        return Err(bad());
    }
    let u64_at = |i: usize| u64::from_be_bytes(b[i..i + 8].try_into().expect("8 bytes"));
    Ok(FileState {
        size: u64_at(0),
        modify_time: (b[8] == 1).then(|| u64_at(9) as i64),
        status: match b[17] {
            0 => Status::Done,
            1 => Status::Failed,
            2 => Status::Partial,
            _ => return Err(bad()),
        },
        position: u64_at(18),
        line: u64_at(26),
        prefix: b[34..].to_vec(),
    })
}

fn node_err(e: flwrs_plugin_kit::state::node::NodeError) -> String {
    format!("the state store: {}", e.message)
}

fn err(e: rusqlite::Error) -> String {
    format!("the state file: {e}")
}

impl State {
    /// The node's store (`server`, `database`).
    pub fn node(store: Arc<NodeStore>) -> State {
        State::Node(store, Mutex::new(None))
    }

    /// The slot the following requests are about (a local file keeps no
    /// slots).
    pub fn at(&self, slot: Option<u32>) {
        if let State::Node(_, at) = self {
            *at.lock() = slot;
        }
    }

    /// The node store, for requests about the current slot.
    fn store(store: &NodeStore, at: &Mutex<Option<u32>>) -> NodeStore {
        match *at.lock() {
            Some(slot) => store.in_slot(slot),
            None => store.clone(),
        }
    }

    pub fn open(path: &Path) -> Result<State, String> {
        let conn = Connection::open(path).map_err(err)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS files (
                 key TEXT PRIMARY KEY,
                 size INTEGER NOT NULL,
                 modify_time INTEGER,
                 prefix BLOB NOT NULL,
                 status TEXT NOT NULL CHECK (status IN ('done', 'failed', 'partial')),
                 position INTEGER NOT NULL,
                 line INTEGER NOT NULL
             );",
        )
        .map_err(err)?;
        Ok(State::Local(Mutex::new(conn)))
    }

    pub fn all(&self) -> Result<HashMap<String, FileState>, String> {
        let conn = match self {
            State::Local(conn) => conn.lock(),
            State::Node(store, at) => {
                let store = Self::store(store, at);
                return store
                    .load_prefix(KEY)
                    .map_err(node_err)?
                    .into_iter()
                    .map(|(k, v)| Ok((k[KEY.len()..].to_string(), decode(&v)?)))
                    .collect();
            }
        };
        let mut stmt = conn
            .prepare("SELECT key, size, modify_time, prefix, status, position, line FROM files")
            .map_err(err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    FileState {
                        size: r.get::<_, i64>(1)? as u64,
                        modify_time: r.get(2)?,
                        prefix: r.get(3)?,
                        status: Status::parse(&r.get::<_, String>(4)?),
                        position: r.get::<_, i64>(5)? as u64,
                        line: r.get::<_, i64>(6)? as u64,
                    },
                ))
            })
            .map_err(err)?;
        rows.collect::<Result<_, _>>().map_err(err)
    }

    pub fn get(&self, key: &str) -> Result<Option<FileState>, String> {
        let conn = match self {
            State::Local(conn) => conn.lock(),
            State::Node(store, at) => {
                let store = Self::store(store, at);
                return store
                    .load(&format!("{KEY}{key}"))
                    .map_err(node_err)?
                    .map(|v| decode(&v))
                    .transpose();
            }
        };
        conn.query_row(
            "SELECT size, modify_time, prefix, status, position, line FROM files WHERE key = ?1",
            [key],
            |r| {
                Ok(FileState {
                    size: r.get::<_, i64>(0)? as u64,
                    modify_time: r.get(1)?,
                    prefix: r.get(2)?,
                    status: Status::parse(&r.get::<_, String>(3)?),
                    position: r.get::<_, i64>(4)? as u64,
                    line: r.get::<_, i64>(5)? as u64,
                })
            },
        )
        .optional()
        .map_err(err)
    }

    pub fn put(&self, key: &str, s: &FileState) -> Result<(), String> {
        let conn = match self {
            State::Local(conn) => conn,
            State::Node(store, at) => {
                let store = Self::store(store, at);
                return store
                    .save(vec![(format!("{KEY}{key}"), Some(encode(s)))])
                    .map_err(node_err);
            }
        };
        conn.lock()
            .execute(
                "INSERT INTO files (key, size, modify_time, prefix, status, position, line)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (key) DO UPDATE SET size = ?2, modify_time = ?3, prefix = ?4,
                     status = ?5, position = ?6, line = ?7",
                params![
                    key,
                    s.size as i64,
                    s.modify_time,
                    s.prefix,
                    s.status.as_str(),
                    s.position as i64,
                    s.line as i64
                ],
            )
            .map(|_| ())
            .map_err(err)
    }

    pub fn remove(&self, key: &str) -> Result<(), String> {
        let conn = match self {
            State::Local(conn) => conn,
            State::Node(store, at) => {
                let store = Self::store(store, at);
                return store
                    .save(vec![(format!("{KEY}{key}"), None)])
                    .map_err(node_err);
            }
        };
        conn.lock()
            .execute("DELETE FROM files WHERE key = ?1", [key])
            .map(|_| ())
            .map_err(err)
    }

    /// Forgets files that are gone (not in `present`).
    pub fn retain(&self, present: &std::collections::HashSet<&str>) -> Result<(), String> {
        let gone: Vec<String> = self
            .all()?
            .into_keys()
            .filter(|k| !present.contains(k.as_str()))
            .collect();
        if let State::Node(store, at) = self {
            let store = Self::store(store, at);
            return store
                .save(
                    gone.into_iter()
                        .map(|k| (format!("{KEY}{k}"), None))
                        .collect(),
                )
                .map_err(node_err);
        }
        for key in gone {
            self.remove(&key)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_files_across_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let s = FileState {
            size: 10,
            modify_time: Some(5),
            prefix: b"ab".to_vec(),
            status: Status::Partial,
            position: 4,
            line: 2,
        };
        {
            let state = State::open(&path).unwrap();
            state.put("a/x.log", &s).unwrap();
            state
                .put(
                    "b",
                    &FileState {
                        status: Status::Done,
                        ..s.clone()
                    },
                )
                .unwrap();
        }
        let state = State::open(&path).unwrap();
        assert_eq!(state.get("a/x.log").unwrap(), Some(s));
        assert_eq!(state.all().unwrap().len(), 2);
        state.retain(&["b"].into_iter().collect()).unwrap();
        assert_eq!(state.get("a/x.log").unwrap(), None);
        assert_eq!(state.get("b").unwrap().unwrap().status, Status::Done);
    }

    #[test]
    fn encodes_a_files_state() {
        for s in [
            FileState {
                size: 10,
                modify_time: Some(-5),
                prefix: b"ab".to_vec(),
                status: Status::Partial,
                position: 4,
                line: 2,
            },
            FileState {
                size: 0,
                modify_time: None,
                prefix: vec![],
                status: Status::Failed,
                position: 0,
                line: 0,
            },
        ] {
            assert_eq!(decode(&encode(&s)).unwrap(), s);
        }
        assert!(decode(b"short").is_err());
    }
}
