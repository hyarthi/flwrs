//! What configurator runs had to say about a node's settings (warnings, or
//! the errors of a refusal a draft keeps anyway), by node and a key of the
//! settings (`configurator::warnings_key`). Live and the draft share them.

use crate::storage::RunNotes;
use flwrs_core::sqlite::rusqlite::{Connection, OptionalExtension, Result, params};
use flwrs_core::sqlite::{Json, SqlTime};

use super::TableNames;
use super::rows::all;
use crate::storage::Store;

/// A node's uploads: name and content hash.
pub(super) fn upload_hashes(
    c: &Connection,
    store: Store,
    node_id: &str,
) -> Result<Vec<(String, String)>> {
    all(
        c,
        &format!(
            "SELECT \"name\", sha256 FROM {} WHERE node_id = ?1",
            store.uploads()
        ),
        [node_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

/// Drops the notes kept for these settings.
pub(super) fn clear_run_notes(c: &Connection, node_id: &str, key: &str) -> Result<()> {
    c.execute(
        "DELETE FROM scene_node_configure_warnings WHERE node_id = ?1 AND args_key = ?2",
        [node_id, key],
    )?;
    Ok(())
}

/// A run's warnings for these settings (clears an earlier refusal).
pub(super) fn put_run_warnings(
    c: &Connection,
    node_id: &str,
    key: &str,
    warnings: &[String],
) -> Result<()> {
    c.execute(
        "INSERT INTO scene_node_configure_warnings (node_id, args_key, warnings, run_time) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT (node_id, args_key) DO UPDATE SET warnings = excluded.warnings, \
             errors = '[]', run_time = excluded.run_time",
        params![node_id, key, Json(warnings), SqlTime(chrono::Local::now())],
    )?;
    Ok(())
}

/// What a run refused about these settings (clears earlier warnings).
pub(super) fn put_run_refusal(
    c: &Connection,
    node_id: &str,
    key: &str,
    errors: &[String],
) -> Result<()> {
    c.execute(
        "INSERT INTO scene_node_configure_warnings (node_id, args_key, warnings, errors, run_time) \
         VALUES (?1, ?2, '[]', ?3, ?4) \
         ON CONFLICT (node_id, args_key) DO UPDATE SET warnings = '[]', \
             errors = excluded.errors, run_time = excluded.run_time",
        params![node_id, key, Json(errors), SqlTime(chrono::Local::now())],
    )?;
    Ok(())
}

/// Keeps the node's `runs` most recent runs' notes.
pub(super) fn keep_recent_runs(c: &Connection, node_id: &str, runs: i64) -> Result<()> {
    c.execute(
        "DELETE FROM scene_node_configure_warnings WHERE node_id = ?1 AND args_key NOT IN \
         (SELECT args_key FROM scene_node_configure_warnings WHERE node_id = ?1 \
          ORDER BY run_time DESC LIMIT ?2)",
        params![node_id, runs],
    )?;
    Ok(())
}

/// The notes of the run behind these settings.
pub(super) fn run_notes(c: &Connection, node_id: &str, key: &str) -> Result<Option<RunNotes>> {
    c.prepare_cached(
        "SELECT warnings, errors, run_time FROM scene_node_configure_warnings \
         WHERE node_id = ?1 AND args_key = ?2",
    )?
    .query_row([node_id, key], |r| {
        let warnings: String = r.get(0)?;
        let errors: String = r.get(1)?;
        Ok(RunNotes {
            warnings: serde_json::from_str(&warnings).unwrap_or_default(),
            errors: serde_json::from_str(&errors).unwrap_or_default(),
            time: r.get::<_, SqlTime>(2)?.0,
        })
    })
    .optional()
}

/// Drops the notes of nodes that are in neither the live graph nor a draft.
pub(super) fn forget_run_notes(c: &Connection) -> Result<()> {
    c.execute(
        "DELETE FROM scene_node_configure_warnings WHERE node_id NOT IN \
         (SELECT id FROM scene_nodes UNION SELECT id FROM scene_draft_nodes)",
        [],
    )?;
    Ok(())
}
