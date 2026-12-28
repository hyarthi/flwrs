//! What configurator runs had to say about a node's settings (warnings, or
//! the errors of a refusal a draft keeps anyway), by node and a key of the
//! settings. Live and the draft share them.

use crate::storage::{RunNotes, Store};

use super::{Client, Result, TableNames, all, exec, json_text, opt};

/// A node's uploads: name and content hash.
pub(super) async fn upload_hashes(
    c: &impl Client,
    store: Store,
    node_id: &str,
) -> Result<Vec<(String, String)>> {
    all(
        c,
        &format!(
            "SELECT \"name\", sha256 FROM {} WHERE node_id = $1",
            store.uploads()
        ),
        &[&node_id],
        |r| Ok((r.try_get(0)?, r.try_get(1)?)),
    )
    .await
}

/// Drops the notes kept for these settings.
pub(super) async fn clear_run_notes(c: &impl Client, node_id: &str, key: &str) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_node_configure_warnings WHERE node_id = $1 AND args_key = $2",
        &[&node_id, &key],
    )
    .await?;
    Ok(())
}

/// A run's warnings for these settings (clears an earlier refusal).
pub(super) async fn put_run_warnings(
    c: &impl Client,
    node_id: &str,
    key: &str,
    warnings: &[String],
) -> Result<()> {
    exec(
        c,
        "INSERT INTO ~.scene_node_configure_warnings (node_id, args_key, warnings, run_time) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (node_id, args_key) DO UPDATE SET warnings = excluded.warnings, \
             errors = '[]', run_time = excluded.run_time",
        &[&node_id, &key, &json_text(warnings)?, &chrono::Local::now()],
    )
    .await?;
    Ok(())
}

/// What a run refused about these settings (clears earlier warnings).
pub(super) async fn put_run_refusal(
    c: &impl Client,
    node_id: &str,
    key: &str,
    errors: &[String],
) -> Result<()> {
    exec(
        c,
        "INSERT INTO ~.scene_node_configure_warnings (node_id, args_key, warnings, errors, run_time) \
         VALUES ($1, $2, '[]', $3, $4) \
         ON CONFLICT (node_id, args_key) DO UPDATE SET warnings = '[]', \
             errors = excluded.errors, run_time = excluded.run_time",
        &[&node_id, &key, &json_text(errors)?, &chrono::Local::now()],
    )
    .await?;
    Ok(())
}

/// Keeps the node's `runs` most recent runs' notes.
pub(super) async fn keep_recent_runs(c: &impl Client, node_id: &str, runs: i64) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_node_configure_warnings WHERE node_id = $1 AND args_key NOT IN \
         (SELECT args_key FROM ~.scene_node_configure_warnings WHERE node_id = $1 \
          ORDER BY run_time DESC LIMIT $2)",
        &[&node_id, &runs],
    )
    .await?;
    Ok(())
}

/// The notes of the run behind these settings.
pub(super) async fn run_notes(
    c: &impl Client,
    node_id: &str,
    key: &str,
) -> Result<Option<RunNotes>> {
    opt(
        c,
        "SELECT warnings, errors, run_time FROM ~.scene_node_configure_warnings \
         WHERE node_id = $1 AND args_key = $2",
        &[&node_id, &key],
        |r| {
            let warnings = super::rows::json_str(r, "warnings")?;
            let errors = super::rows::json_str(r, "errors")?;
            Ok(RunNotes {
                warnings: serde_json::from_str(&warnings).unwrap_or_default(),
                errors: serde_json::from_str(&errors).unwrap_or_default(),
                time: r.try_get(2)?,
            })
        },
    )
    .await
}

/// Drops the notes of nodes that are in neither the live graph nor a draft.
pub(super) async fn forget_run_notes(c: &impl Client) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_node_configure_warnings WHERE node_id NOT IN \
         (SELECT id FROM ~.scene_nodes UNION SELECT id FROM ~.scene_draft_nodes)",
        &[],
    )
    .await?;
    Ok(())
}
