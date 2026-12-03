//! What configurator runs had to say about a node's settings (warnings, or
//! the errors of a refusal a draft keeps anyway), by node and a key of the
//! settings (`configurator::warnings_key`). Live and the draft share them.

use crate::storage::RunNotes;
use sqlx::{AssertSqlSafe, SqliteConnection};

use super::TableNames;
use crate::storage::Store;

/// A node's uploads: name and content hash.
pub(super) async fn upload_hashes(
    conn: &mut SqliteConnection,
    store: Store,
    node_id: &str,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT \"name\", sha256 FROM {} WHERE node_id = $1",
        store.uploads()
    )))
    .bind(node_id)
    .fetch_all(conn)
    .await
}

/// Drops the notes kept for these settings.
pub(super) async fn clear_run_notes(
    conn: &mut SqliteConnection,
    node_id: &str,
    key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM scene_node_configure_warnings WHERE node_id = $1 AND args_key = $2")
        .bind(node_id)
        .bind(key)
        .execute(conn)
        .await?;
    Ok(())
}

/// A run's warnings for these settings (clears an earlier refusal).
pub(super) async fn put_run_warnings(
    conn: &mut SqliteConnection,
    node_id: &str,
    key: &str,
    warnings: &[String],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO scene_node_configure_warnings (node_id, args_key, warnings, run_time) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (node_id, args_key) DO UPDATE SET warnings = excluded.warnings, \
             errors = '[]', run_time = excluded.run_time",
    )
    .bind(node_id)
    .bind(key)
    .bind(serde_json::to_string(warnings).expect("strings serialize"))
    .bind(chrono::Local::now())
    .execute(conn)
    .await?;
    Ok(())
}

/// What a run refused about these settings (clears earlier warnings).
pub(super) async fn put_run_refusal(
    conn: &mut SqliteConnection,
    node_id: &str,
    key: &str,
    errors: &[String],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO scene_node_configure_warnings (node_id, args_key, warnings, errors, run_time) \
         VALUES ($1, $2, '[]', $3, $4) \
         ON CONFLICT (node_id, args_key) DO UPDATE SET warnings = '[]', \
             errors = excluded.errors, run_time = excluded.run_time",
    )
    .bind(node_id)
    .bind(key)
    .bind(serde_json::to_string(errors).expect("strings serialize"))
    .bind(chrono::Local::now())
    .execute(conn)
    .await?;
    Ok(())
}

/// Keeps the node's `runs` most recent runs' notes.
pub(super) async fn keep_recent_runs(
    conn: &mut SqliteConnection,
    node_id: &str,
    runs: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM scene_node_configure_warnings WHERE node_id = $1 AND args_key NOT IN \
         (SELECT args_key FROM scene_node_configure_warnings WHERE node_id = $1 \
          ORDER BY run_time DESC LIMIT $2)",
    )
    .bind(node_id)
    .bind(runs)
    .execute(conn)
    .await?;
    Ok(())
}

/// The notes of the run behind these settings.
pub(super) async fn run_notes(
    conn: &mut SqliteConnection,
    node_id: &str,
    key: &str,
) -> Result<Option<RunNotes>, sqlx::Error> {
    let row: Option<(String, String, chrono::DateTime<chrono::Local>)> = sqlx::query_as(
        "SELECT warnings, errors, run_time FROM scene_node_configure_warnings \
         WHERE node_id = $1 AND args_key = $2",
    )
    .bind(node_id)
    .bind(key)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|(warnings, errors, time)| RunNotes {
        warnings: serde_json::from_str(&warnings).unwrap_or_default(),
        errors: serde_json::from_str(&errors).unwrap_or_default(),
        time,
    }))
}

/// Drops the notes of nodes that are in neither the live graph nor a draft.
pub(super) async fn forget_run_notes(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM scene_node_configure_warnings WHERE node_id NOT IN \
         (SELECT id FROM scene_nodes UNION SELECT id FROM scene_draft_nodes)",
    )
    .execute(conn)
    .await?;
    Ok(())
}
