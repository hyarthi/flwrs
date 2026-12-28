use crate::storage::{NewProbe, ProbeRow};
use flwrs_core::mysql::Conn;
use flwrs_core::mysql::mysql_async::Row;

use super::rows::{col, time};
use super::{Result, all, exec, now, one, v};

const COLUMNS: &str = "\"name\", os, arch, sha256, \"size\", create_time, update_time";

fn probe(r: &Row) -> Result<ProbeRow> {
    Ok(ProbeRow {
        name: col(r, "name")?,
        os: col(r, "os")?,
        arch: col(r, "arch")?,
        sha256: col(r, "sha256")?,
        size: col(r, "size")?,
        create_time: time(r, "create_time")?,
        update_time: time(r, "update_time")?,
    })
}

pub(super) async fn list(c: &mut Conn) -> Result<Vec<ProbeRow>> {
    all(
        c,
        &format!("SELECT {COLUMNS} FROM ~.probes ORDER BY \"name\""),
        vec![],
        probe,
    )
    .await
}

pub(super) async fn get(c: &mut Conn, name: &str) -> Result<(ProbeRow, Vec<u8>)> {
    one(
        c,
        &format!("SELECT {COLUMNS}, content FROM ~.probes WHERE \"name\" = ?"),
        vec![v(name)],
        |r| Ok((probe(r)?, col(r, "content")?)),
    )
    .await
}

pub(super) async fn put(c: &mut Conn, p: &NewProbe<'_>) -> Result<ProbeRow> {
    let t = now();
    exec(
        c,
        "INSERT INTO ~.probes (\"name\", os, arch, content, sha256, \"size\", create_time, update_time) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON DUPLICATE KEY UPDATE os = VALUES(os), arch = VALUES(arch), content = VALUES(content), \
             sha256 = VALUES(sha256), \"size\" = VALUES(\"size\"), update_time = VALUES(update_time)",
        vec![
            v(p.name),
            v(p.os),
            v(p.arch),
            v(p.content),
            v(p.sha256),
            v(p.content.len() as i64),
            t.clone(),
            t,
        ],
    )
    .await?;
    let (row, _) = get(c, p.name).await?;
    Ok(row)
}

pub(super) async fn delete(c: &mut Conn, name: &str) -> Result<u64> {
    exec(c, "DELETE FROM ~.probes WHERE \"name\" = ?", vec![v(name)]).await
}
