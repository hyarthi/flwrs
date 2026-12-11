//! What the source has read: per file its size, modify time, first bytes
//! (to tell a file that grew from one that was replaced), and how far it
//! got (bytes for lines, records for records), in a SQLite file in the
//! node's folder. Kept across restarts.

use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;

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

pub struct State {
    conn: Mutex<Connection>,
}

fn err(e: rusqlite::Error) -> String {
    format!("the state file: {e}")
}

impl State {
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
        Ok(State {
            conn: Mutex::new(conn),
        })
    }

    pub fn all(&self) -> Result<HashMap<String, FileState>, String> {
        let conn = self.conn.lock();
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
        let conn = self.conn.lock();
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
        self.conn
            .lock()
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
        self.conn
            .lock()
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
}
