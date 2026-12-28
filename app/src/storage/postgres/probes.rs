use crate::storage::{NewProbe, ProbeRow};
use chrono::Local;
use flwrs_core::postgres::tokio_postgres::Row;

use super::{Client, Result, all, exec, one};

const COLUMNS: &str = "\"name\", os, arch, sha256, \"size\", create_time, update_time";

fn probe(r: &Row) -> Result<ProbeRow> {
    Ok(ProbeRow {
        name: r.try_get("name")?,
        os: r.try_get("os")?,
        arch: r.try_get("arch")?,
        sha256: r.try_get("sha256")?,
        size: r.try_get("size")?,
        create_time: r.try_get("create_time")?,
        update_time: r.try_get("update_time")?,
    })
}

pub(super) async fn list(c: &impl Client) -> Result<Vec<ProbeRow>> {
    all(
        c,
        &format!("SELECT {COLUMNS} FROM ~.probes ORDER BY \"name\""),
        &[],
        probe,
    )
    .await
}

pub(super) async fn get(c: &impl Client, name: &str) -> Result<(ProbeRow, Vec<u8>)> {
    one(
        c,
        &format!("SELECT {COLUMNS}, content FROM ~.probes WHERE \"name\" = $1"),
        &[&name],
        |r| Ok((probe(r)?, r.try_get("content")?)),
    )
    .await
}

pub(super) async fn put(c: &impl Client, p: &NewProbe<'_>) -> Result<ProbeRow> {
    let size = p.content.len() as i64;
    let now = Local::now();
    one(
        c,
        &format!(
            "INSERT INTO ~.probes (\"name\", os, arch, content, sha256, \"size\", create_time, update_time) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $7) \
             ON CONFLICT (\"name\") DO UPDATE SET os = $2, arch = $3, content = $4, sha256 = $5, \
                 \"size\" = $6, update_time = $7 \
             RETURNING {COLUMNS}"
        ),
        &[&p.name, &p.os, &p.arch, &p.content, &p.sha256, &size, &now],
        probe,
    )
    .await
}

pub(super) async fn delete(c: &impl Client, name: &str) -> Result<u64> {
    exec(c, "DELETE FROM ~.probes WHERE \"name\" = $1", &[&name]).await
}
