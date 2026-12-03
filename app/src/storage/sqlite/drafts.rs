//! SQLite queries for drafts' own rows (the graph's rows go through
//! `scenes` with `Store::Draft`).

use crate::modules::node_config::SceneDefaults;
use crate::storage::{DraftRow, RowKind, RowMeta, Store};

use super::TableNames;
use crate::modules::scene::service::{EdgeRow, NodeRow, NodeUpload, Scene};
use chrono::Local;
use flwrs_types::groups::Group;
use sqlx::sqlite::SqliteRow;
use sqlx::{AssertSqlSafe, FromRow, Sqlite, SqliteConnection};

/// Resets a submit's mark (in an `UPDATE scene_drafts SET …`).
const CLEAR_SUBMIT: &str = "submit_state = NULL, submit_problems = NULL, submit_message = NULL, submit_time = NULL, submit_id = NULL";

/// Clears the mark. Returns whether there was one.
pub(super) async fn clear_submit(
    conn: &mut SqliteConnection,
    scene_id: &str,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(AssertSqlSafe(format!(
        "UPDATE scene_drafts SET {CLEAR_SUBMIT} WHERE scene_id = $1 AND submit_state IS NOT NULL"
    )))
    .bind(scene_id)
    .execute(conn)
    .await?
    .rows_affected())
}

pub(super) async fn mark_waiting(
    conn: &mut SqliteConnection,
    scene_id: &str,
    id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE scene_drafts SET submit_state = 'WAITING', submit_problems = '[]', \
             submit_message = NULL, submit_time = $1, submit_id = $2 WHERE scene_id = $3",
    )
    .bind(Local::now())
    .bind(id)
    .bind(scene_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// The problems of the wait `id`, if it's still the draft's.
pub(super) async fn set_wait_problems(
    conn: &mut SqliteConnection,
    scene_id: &str,
    id: &str,
    problems: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE scene_drafts SET submit_problems = $1 WHERE scene_id = $2 AND submit_id = $3",
    )
    .bind(problems)
    .bind(scene_id)
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Ends the wait `id` as `FAILED`, if it's still the draft's.
pub(super) async fn mark_failed(
    conn: &mut SqliteConnection,
    scene_id: &str,
    id: &str,
    problems: &str,
    message: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE scene_drafts SET submit_state = 'FAILED', submit_problems = $1, submit_message = $2, \
             submit_time = $3, submit_id = NULL WHERE scene_id = $4 AND submit_id = $5",
    )
    .bind(problems)
    .bind(message)
    .bind(Local::now())
    .bind(scene_id)
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Every `WAITING` mark becomes `FAILED` (at start-up).
pub(super) async fn fail_all_waiting(
    conn: &mut SqliteConnection,
    message: &str,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE scene_drafts SET submit_state = 'FAILED', submit_message = $1, submit_time = $2, \
             submit_id = NULL WHERE submit_state = 'WAITING'",
    )
    .bind(message)
    .bind(Local::now())
    .execute(conn)
    .await?
    .rows_affected())
}

pub(super) async fn get(
    conn: &mut SqliteConnection,
    scene_id: &str,
) -> Result<Option<DraftRow>, sqlx::Error> {
    sqlx::query_as::<Sqlite, DraftRow>("SELECT * FROM scene_drafts WHERE scene_id = $1")
        .bind(scene_id)
        .fetch_optional(conn)
        .await
}

/// A draft of `scene`'s settings as they are now.
pub(super) async fn insert(
    conn: &mut SqliteConnection,
    scene: &Scene,
    base_hash: &str,
) -> Result<DraftRow, sqlx::Error> {
    sqlx::query_as::<Sqlite, DraftRow>(
        "INSERT INTO scene_drafts (scene_id, base_revision, \"name\", max_hops, defaults, \"groups\", base_hash) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
    )
    .bind(&scene.id)
    .bind(scene.revision)
    .bind(&scene.name)
    .bind(scene.max_hops)
    .bind(sqlx::types::Json(&scene.defaults))
    .bind(sqlx::types::Json(&scene.groups))
    .bind(base_hash)
    .fetch_one(conn)
    .await
}

/// Marks the draft as changed now (a submit's mark no longer applies).
pub(super) async fn touched(
    conn: &mut SqliteConnection,
    scene_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE scene_drafts SET update_time = $1, {CLEAR_SUBMIT} WHERE scene_id = $2"
    )))
    .bind(Local::now())
    .bind(scene_id)
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn set_settings(
    conn: &mut SqliteConnection,
    scene_id: &str,
    name: &str,
    max_hops: Option<u32>,
    defaults: &SceneDefaults,
    groups: &[Group],
) -> Result<(), sqlx::Error> {
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE scene_drafts SET \"name\" = $1, max_hops = $2, defaults = $3, \"groups\" = $4, update_time = $5, \
             {CLEAR_SUBMIT} WHERE scene_id = $6"
    )))
    .bind(name)
    .bind(max_hops)
    .bind(sqlx::types::Json(defaults))
    .bind(sqlx::types::Json(groups))
    .bind(Local::now())
    .bind(scene_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// The settings' base and conflict (a rebase or a resolution).
pub(super) async fn set_settings_meta(
    conn: &mut SqliteConnection,
    scene_id: &str,
    base_hash: &str,
    conflict: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE scene_drafts SET base_hash = $1, conflict = $2 WHERE scene_id = $3")
        .bind(base_hash)
        .bind(conflict)
        .bind(scene_id)
        .execute(conn)
        .await?;
    Ok(())
}

pub(super) async fn set_base_revision(
    conn: &mut SqliteConnection,
    scene_id: &str,
    revision: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE scene_drafts SET base_revision = $1 WHERE scene_id = $2")
        .bind(revision)
        .bind(scene_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Deletes the draft (its rows and uploads go by cascade).
pub(super) async fn delete(
    conn: &mut SqliteConnection,
    scene_id: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM scene_drafts WHERE scene_id = $1")
        .bind(scene_id)
        .execute(conn)
        .await?;
    Ok(result.rows_affected())
}

// --- nodes and edges, tombstones included ---

pub(super) async fn all_nodes(
    conn: &mut SqliteConnection,
    scene_id: &str,
) -> Result<Vec<(NodeRow, RowMeta)>, sqlx::Error> {
    let rows: Vec<SqliteRow> =
        sqlx::query("SELECT * FROM scene_draft_nodes WHERE scene_id = $1 ORDER BY create_time, id")
            .bind(scene_id)
            .fetch_all(conn)
            .await?;
    rows.iter()
        .map(|r| Ok((NodeRow::from_row(r)?, RowMeta::from_row(r)?)))
        .collect()
}

pub(super) async fn all_edges(
    conn: &mut SqliteConnection,
    scene_id: &str,
) -> Result<Vec<(EdgeRow, RowMeta)>, sqlx::Error> {
    let rows: Vec<SqliteRow> =
        sqlx::query("SELECT * FROM scene_draft_edges WHERE scene_id = $1 ORDER BY create_time, id")
            .bind(scene_id)
            .fetch_all(conn)
            .await?;
    rows.iter()
        .map(|r| Ok((EdgeRow::from_row(r)?, RowMeta::from_row(r)?)))
        .collect()
}

/// A node's or edge's own columns, tombstone or not.
pub(super) async fn meta(
    conn: &mut SqliteConnection,
    kind: RowKind,
    scene_id: &str,
    id: &str,
) -> Result<Option<RowMeta>, sqlx::Error> {
    let table = kind.draft_table();
    sqlx::query_as::<Sqlite, RowMeta>(AssertSqlSafe(format!(
        "SELECT id, base_hash, removed, conflict FROM {table} WHERE scene_id = $1 AND id = $2"
    )))
    .bind(scene_id)
    .bind(id)
    .fetch_optional(conn)
    .await
}

pub(super) async fn set_meta(
    conn: &mut SqliteConnection,
    kind: RowKind,
    id: &str,
    meta: &RowMeta,
) -> Result<(), sqlx::Error> {
    let table = kind.draft_table();
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE {table} SET base_hash = $1, removed = $2, conflict = $3, update_time = $4 WHERE id = $5"
    )))
    .bind(meta.base_hash.as_deref())
    .bind(meta.removed)
    .bind(meta.conflict.as_deref())
    .bind(Local::now())
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Deletes a node's or edge's row (a node's edges and uploads go with it).
pub(super) async fn delete_row(
    conn: &mut SqliteConnection,
    kind: RowKind,
    id: &str,
) -> Result<(), sqlx::Error> {
    let table = kind.draft_table();
    sqlx::query(AssertSqlSafe(format!("DELETE FROM {table} WHERE id = $1")))
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Writes a live node's content into the draft (a new row, or over the
/// draft's row with the same id), with its own columns.
pub(super) async fn put_node(
    conn: &mut SqliteConnection,
    row: &NodeRow,
    meta: &RowMeta,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO scene_draft_nodes (id, \"name\", scene_id, \"type\", plugin_id, plugin_version, config, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) \
         ON CONFLICT (id) DO UPDATE SET \"name\" = excluded.\"name\", \"type\" = excluded.\"type\", \
             plugin_id = excluded.plugin_id, plugin_version = excluded.plugin_version, \
             config = excluded.config, update_time = excluded.update_time, \
             base_hash = excluded.base_hash, removed = excluded.removed, conflict = excluded.conflict, \
             ui = COALESCE(excluded.ui, scene_draft_nodes.ui)",
    )
    .bind(&row.id)
    .bind(&row.name)
    .bind(&row.scene_id)
    .bind(&row.node_type)
    .bind(&row.plugin_id)
    .bind(&row.plugin_version)
    .bind(&row.config)
    .bind(row.create_time)
    .bind(row.update_time)
    .bind(meta.base_hash.as_deref())
    .bind(meta.removed)
    .bind(meta.conflict.as_deref())
    .bind(&row.ui)
    .execute(conn)
    .await?;
    Ok(())
}

/// As [`put_node`], for an edge.
pub(super) async fn put_edge(
    conn: &mut SqliteConnection,
    row: &EdgeRow,
    meta: &RowMeta,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO scene_draft_edges (id, \"name\", scene_id, source_node_id, target_node_id, mapping, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
         ON CONFLICT (id) DO UPDATE SET \"name\" = excluded.\"name\", \
             source_node_id = excluded.source_node_id, target_node_id = excluded.target_node_id, \
             mapping = excluded.mapping, update_time = excluded.update_time, \
             base_hash = excluded.base_hash, removed = excluded.removed, conflict = excluded.conflict, \
             ui = COALESCE(excluded.ui, scene_draft_edges.ui)",
    )
    .bind(&row.id)
    .bind(&row.name)
    .bind(&row.scene_id)
    .bind(&row.source_node_id)
    .bind(&row.target_node_id)
    .bind(&row.mapping)
    .bind(row.create_time)
    .bind(row.update_time)
    .bind(meta.base_hash.as_deref())
    .bind(meta.removed)
    .bind(meta.conflict.as_deref())
    .bind(&row.ui)
    .execute(conn)
    .await?;
    Ok(())
}

/// Makes `node_id`'s uploads in `store` exactly `uploads`.
pub(super) async fn replace_uploads(
    conn: &mut SqliteConnection,
    store: Store,
    node_id: &str,
    uploads: &[NodeUpload],
) -> Result<(), sqlx::Error> {
    sqlx::query(AssertSqlSafe(format!(
        "DELETE FROM {} WHERE node_id = $1",
        store.uploads()
    )))
    .bind(node_id)
    .execute(&mut *conn)
    .await?;
    for u in uploads {
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {} (node_id, \"name\", sha256, \"size\", create_time) VALUES ($1, $2, $3, $4, $5)",
            store.uploads()
        )))
        .bind(node_id)
        .bind(&u.name)
        .bind(&u.sha256)
        .bind(u.size)
        .bind(u.create_time)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Every upload of the scene's draft nodes, tombstones included.
pub(super) async fn all_uploads(
    conn: &mut SqliteConnection,
    scene_id: &str,
) -> Result<Vec<NodeUpload>, sqlx::Error> {
    sqlx::query_as::<Sqlite, NodeUpload>(
        "SELECT u.* FROM scene_draft_node_uploads u JOIN scene_draft_nodes n ON n.id = u.node_id \
         WHERE n.scene_id = $1 ORDER BY u.node_id, u.\"name\"",
    )
    .bind(scene_id)
    .fetch_all(conn)
    .await
}
