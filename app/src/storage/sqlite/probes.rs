use crate::storage::{NewProbe, ProbeRow};
use chrono::Local;
use flwrs_core::sqlite::SqlTime;
use flwrs_core::sqlite::rusqlite::{Connection, Result, Row, params};

use super::rows::{all, time};

const COLUMNS: &str = "\"name\", os, arch, sha256, \"size\", create_time, update_time";

fn probe(r: &Row<'_>) -> Result<ProbeRow> {
    Ok(ProbeRow {
        name: r.get("name")?,
        os: r.get("os")?,
        arch: r.get("arch")?,
        sha256: r.get("sha256")?,
        size: r.get("size")?,
        create_time: time(r, "create_time")?,
        update_time: time(r, "update_time")?,
    })
}

pub(super) fn list(c: &Connection) -> Result<Vec<ProbeRow>> {
    all(
        c,
        &format!("SELECT {COLUMNS} FROM probes ORDER BY \"name\""),
        [],
        probe,
    )
}

pub(super) fn get(c: &Connection, name: &str) -> Result<(ProbeRow, Vec<u8>)> {
    c.prepare_cached(&format!(
        "SELECT {COLUMNS}, content FROM probes WHERE \"name\" = ?1"
    ))?
    .query_row([name], |r| Ok((probe(r)?, r.get("content")?)))
}

pub(super) fn put(c: &Connection, p: &OwnedProbe) -> Result<ProbeRow> {
    let now = SqlTime(Local::now());
    c.prepare_cached(&format!(
        "INSERT INTO probes (\"name\", os, arch, content, sha256, \"size\", create_time, update_time) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7) \
         ON CONFLICT (\"name\") DO UPDATE SET os = ?2, arch = ?3, content = ?4, sha256 = ?5, \
             \"size\" = ?6, update_time = ?7 \
         RETURNING {COLUMNS}"
    ))?
    .query_row(
        params![
            p.name,
            p.os,
            p.arch,
            p.content,
            p.sha256,
            p.content.len() as i64,
            now
        ],
        probe,
    )
}

pub(super) fn delete(c: &Connection, name: &str) -> Result<u64> {
    Ok(c.execute("DELETE FROM probes WHERE \"name\" = ?1", [name])? as u64)
}

/// [`NewProbe`] with its own data, to send to the blocking thread.
pub(super) struct OwnedProbe {
    name: String,
    os: Option<String>,
    arch: Option<String>,
    content: Vec<u8>,
    sha256: String,
}

impl From<&NewProbe<'_>> for OwnedProbe {
    fn from(p: &NewProbe<'_>) -> Self {
        Self {
            name: p.name.into(),
            os: p.os.map(Into::into),
            arch: p.arch.map(Into::into),
            content: p.content.to_vec(),
            sha256: p.sha256.into(),
        }
    }
}
