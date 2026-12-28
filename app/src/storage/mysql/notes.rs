//! What configurator runs had to say about a node's settings (warnings, or
//! the errors of a refusal a draft keeps anyway), by node and a key of the
//! settings. Live and the draft share them.

use crate::storage::{RunNotes, Store};

use super::rows::{at, time};
use super::{Result, TableNames, all, exec, json_text, now, opt, v};
use flwrs_core::mysql::Conn;

/// A node's uploads: name and content hash.
pub(super) async fn upload_hashes(
    c: &mut Conn,
    store: Store,
    node_id: &str,
) -> Result<Vec<(String, String)>> {
    all(
        c,
        &format!(
            "SELECT \"name\", sha256 FROM {} WHERE node_id = ?",
            store.uploads()
        ),
        vec![v(node_id)],
        |r| Ok((at(r, 0)?, at(r, 1)?)),
    )
    .await
}

/// Drops the notes kept for these settings.
pub(super) async fn clear_run_notes(c: &mut Conn, node_id: &str, key: &str) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_node_configure_warnings WHERE node_id = ? AND args_key = ?",
        vec![v(node_id), v(key)],
    )
    .await?;
    Ok(())
}

/// A run's warnings for these settings (clears an earlier refusal).
pub(super) async fn put_run_warnings(
    c: &mut Conn,
    node_id: &str,
    key: &str,
    warnings: &[String],
) -> Result<()> {
    exec(
        c,
        "INSERT INTO ~.scene_node_configure_warnings (node_id, args_key, warnings, run_time) \
         VALUES (?, ?, ?, ?) \
         ON DUPLICATE KEY UPDATE warnings = VALUES(warnings), errors = '[]', run_time = VALUES(run_time)",
        vec![v(node_id), v(key), v(json_text(warnings)?), now()],
    )
    .await?;
    Ok(())
}

/// What a run refused about these settings (clears earlier warnings).
pub(super) async fn put_run_refusal(
    c: &mut Conn,
    node_id: &str,
    key: &str,
    errors: &[String],
) -> Result<()> {
    exec(
        c,
        "INSERT INTO ~.scene_node_configure_warnings (node_id, args_key, warnings, errors, run_time) \
         VALUES (?, ?, '[]', ?, ?) \
         ON DUPLICATE KEY UPDATE warnings = '[]', errors = VALUES(errors), run_time = VALUES(run_time)",
        vec![v(node_id), v(key), v(json_text(errors)?), now()],
    )
    .await?;
    Ok(())
}

/// Keeps the node's `runs` most recent runs' notes (the kept keys read
/// through a derived table: MySQL takes neither a LIMIT in an IN subquery
/// nor a subquery on the table a DELETE changes).
pub(super) async fn keep_recent_runs(c: &mut Conn, node_id: &str, runs: i64) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_node_configure_warnings WHERE node_id = ? AND args_key NOT IN \
         (SELECT args_key FROM (SELECT args_key FROM ~.scene_node_configure_warnings WHERE node_id = ? \
          ORDER BY run_time DESC LIMIT ?) AS kept)",
        vec![v(node_id), v(node_id), v(runs)],
    )
    .await?;
    Ok(())
}

/// The notes of the run behind these settings.
pub(super) async fn run_notes(c: &mut Conn, node_id: &str, key: &str) -> Result<Option<RunNotes>> {
    opt(
        c,
        "SELECT warnings, errors, run_time FROM ~.scene_node_configure_warnings \
         WHERE node_id = ? AND args_key = ?",
        vec![v(node_id), v(key)],
        |r| {
            let warnings: String = at(r, 0)?;
            let errors: String = at(r, 1)?;
            Ok(RunNotes {
                warnings: serde_json::from_str(&warnings).unwrap_or_default(),
                errors: serde_json::from_str(&errors).unwrap_or_default(),
                time: time(r, "run_time")?,
            })
        },
    )
    .await
}

/// Drops the notes of nodes that are in neither the live graph nor a draft.
pub(super) async fn forget_run_notes(c: &mut Conn) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_node_configure_warnings WHERE node_id NOT IN \
         (SELECT id FROM ~.scene_nodes UNION SELECT id FROM ~.scene_draft_nodes)",
        vec![],
    )
    .await?;
    Ok(())
}
