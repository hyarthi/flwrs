//! SQLite queries for drafts' own rows (the graph's rows go through
//! `scenes` with `Store::Draft`).

use crate::modules::node_config::SceneDefaults;
use crate::storage::{DraftRow, RowKind, RowMeta, Store};

use super::TableNames;
use super::rows::{self, all};
use crate::modules::scene::service::{EdgeRow, NodeRow, NodeUpload, Scene};
use chrono::Local;
use flwrs_core::sqlite::rusqlite::{Connection, OptionalExtension, Result, params};
use flwrs_core::sqlite::{Json, SqlTime};
use flwrs_types::groups::Group;

/// Resets a submit's mark (in an `UPDATE scene_drafts SET …`).
const CLEAR_SUBMIT: &str = "submit_state = NULL, submit_problems = NULL, submit_message = NULL, submit_time = NULL, submit_id = NULL";

/// Clears the mark. Returns whether there was one.
pub(super) fn clear_submit(c: &Connection, scene_id: &str) -> Result<u64> {
    let n = c.execute(
        &format!(
            "UPDATE scene_drafts SET {CLEAR_SUBMIT} WHERE scene_id = ?1 AND submit_state IS NOT NULL"
        ),
        [scene_id],
    )?;
    Ok(n as u64)
}

pub(super) fn mark_waiting(c: &Connection, scene_id: &str, id: &str) -> Result<()> {
    c.execute(
        "UPDATE scene_drafts SET submit_state = 'WAITING', submit_problems = '[]', \
             submit_message = NULL, submit_time = ?1, submit_id = ?2 WHERE scene_id = ?3",
        params![SqlTime(Local::now()), id, scene_id],
    )?;
    Ok(())
}

/// The problems of the wait `id`, if it's still the draft's.
pub(super) fn set_wait_problems(
    c: &Connection,
    scene_id: &str,
    id: &str,
    problems: &str,
) -> Result<()> {
    c.execute(
        "UPDATE scene_drafts SET submit_problems = ?1 WHERE scene_id = ?2 AND submit_id = ?3",
        [problems, scene_id, id],
    )?;
    Ok(())
}

/// Ends the wait `id` as `FAILED`, if it's still the draft's.
pub(super) fn mark_failed(
    c: &Connection,
    scene_id: &str,
    id: &str,
    problems: &str,
    message: Option<&str>,
) -> Result<()> {
    c.execute(
        "UPDATE scene_drafts SET submit_state = 'FAILED', submit_problems = ?1, submit_message = ?2, \
             submit_time = ?3, submit_id = NULL WHERE scene_id = ?4 AND submit_id = ?5",
        params![problems, message, SqlTime(Local::now()), scene_id, id],
    )?;
    Ok(())
}

/// Every `WAITING` mark becomes `FAILED` (at start-up).
pub(super) fn fail_all_waiting(c: &Connection, message: &str) -> Result<u64> {
    let n = c.execute(
        "UPDATE scene_drafts SET submit_state = 'FAILED', submit_message = ?1, submit_time = ?2, \
             submit_id = NULL WHERE submit_state = 'WAITING'",
        params![message, SqlTime(Local::now())],
    )?;
    Ok(n as u64)
}

pub(super) fn get(c: &Connection, scene_id: &str) -> Result<Option<DraftRow>> {
    c.prepare_cached("SELECT * FROM scene_drafts WHERE scene_id = ?1")?
        .query_row([scene_id], rows::draft)
        .optional()
}

/// A draft of `scene`'s settings as they are now.
pub(super) fn insert(c: &Connection, scene: &Scene, base_hash: &str) -> Result<DraftRow> {
    c.prepare_cached(
        "INSERT INTO scene_drafts (scene_id, base_revision, \"name\", max_hops, defaults, \"groups\", base_hash) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING *",
    )?
    .query_row(
        params![
            scene.id,
            scene.revision,
            scene.name,
            scene.max_hops,
            Json(&scene.defaults),
            Json(&scene.groups),
            base_hash
        ],
        rows::draft,
    )
}

/// Marks the draft as changed now (a submit's mark no longer applies).
pub(super) fn touched(c: &Connection, scene_id: &str) -> Result<()> {
    c.execute(
        &format!("UPDATE scene_drafts SET update_time = ?1, {CLEAR_SUBMIT} WHERE scene_id = ?2"),
        params![SqlTime(Local::now()), scene_id],
    )?;
    Ok(())
}

pub(super) fn set_settings(
    c: &Connection,
    scene_id: &str,
    name: &str,
    max_hops: Option<u32>,
    defaults: &SceneDefaults,
    groups: &[Group],
) -> Result<()> {
    c.execute(
        &format!(
            "UPDATE scene_drafts SET \"name\" = ?1, max_hops = ?2, defaults = ?3, \"groups\" = ?4, update_time = ?5, \
                 {CLEAR_SUBMIT} WHERE scene_id = ?6"
        ),
        params![
            name,
            max_hops,
            Json(defaults),
            Json(groups),
            SqlTime(Local::now()),
            scene_id
        ],
    )?;
    Ok(())
}

/// The settings' base and conflict (a rebase or a resolution).
pub(super) fn set_settings_meta(
    c: &Connection,
    scene_id: &str,
    base_hash: &str,
    conflict: Option<&str>,
) -> Result<()> {
    c.execute(
        "UPDATE scene_drafts SET base_hash = ?1, conflict = ?2 WHERE scene_id = ?3",
        params![base_hash, conflict, scene_id],
    )?;
    Ok(())
}

pub(super) fn set_base_revision(c: &Connection, scene_id: &str, revision: i64) -> Result<()> {
    c.execute(
        "UPDATE scene_drafts SET base_revision = ?1 WHERE scene_id = ?2",
        params![revision, scene_id],
    )?;
    Ok(())
}

/// Deletes the draft (its rows and uploads go by cascade).
pub(super) fn delete(c: &Connection, scene_id: &str) -> Result<u64> {
    Ok(c.execute("DELETE FROM scene_drafts WHERE scene_id = ?1", [scene_id])? as u64)
}

// --- nodes and edges, tombstones included ---

pub(super) fn all_nodes(c: &Connection, scene_id: &str) -> Result<Vec<(NodeRow, RowMeta)>> {
    all(
        c,
        "SELECT * FROM scene_draft_nodes WHERE scene_id = ?1 ORDER BY create_time, id",
        [scene_id],
        |r| Ok((rows::node(r)?, rows::row_meta(r)?)),
    )
}

pub(super) fn all_edges(c: &Connection, scene_id: &str) -> Result<Vec<(EdgeRow, RowMeta)>> {
    all(
        c,
        "SELECT * FROM scene_draft_edges WHERE scene_id = ?1 ORDER BY create_time, id",
        [scene_id],
        |r| Ok((rows::edge(r)?, rows::row_meta(r)?)),
    )
}

/// A node's or edge's own columns, tombstone or not.
pub(super) fn meta(
    c: &Connection,
    kind: RowKind,
    scene_id: &str,
    id: &str,
) -> Result<Option<RowMeta>> {
    let table = kind.draft_table();
    c.prepare_cached(&format!(
        "SELECT id, base_hash, removed, conflict FROM {table} WHERE scene_id = ?1 AND id = ?2"
    ))?
    .query_row([scene_id, id], rows::row_meta)
    .optional()
}

pub(super) fn set_meta(c: &Connection, kind: RowKind, id: &str, meta: &RowMeta) -> Result<()> {
    let table = kind.draft_table();
    c.execute(
        &format!(
            "UPDATE {table} SET base_hash = ?1, removed = ?2, conflict = ?3, update_time = ?4 WHERE id = ?5"
        ),
        params![
            meta.base_hash,
            meta.removed,
            meta.conflict,
            SqlTime(Local::now()),
            id
        ],
    )?;
    Ok(())
}

/// Deletes a node's or edge's row (a node's edges and uploads go with it).
pub(super) fn delete_row(c: &Connection, kind: RowKind, id: &str) -> Result<()> {
    let table = kind.draft_table();
    c.execute(&format!("DELETE FROM {table} WHERE id = ?1"), [id])?;
    Ok(())
}

/// Writes a live node's content into the draft (a new row, or over the
/// draft's row with the same id), with its own columns.
pub(super) fn put_node(c: &Connection, row: &NodeRow, meta: &RowMeta) -> Result<()> {
    c.execute(
        "INSERT INTO scene_draft_nodes (id, \"name\", scene_id, \"type\", plugin_id, plugin_version, config, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
         ON CONFLICT (id) DO UPDATE SET \"name\" = excluded.\"name\", \"type\" = excluded.\"type\", \
             plugin_id = excluded.plugin_id, plugin_version = excluded.plugin_version, \
             config = excluded.config, update_time = excluded.update_time, \
             base_hash = excluded.base_hash, removed = excluded.removed, conflict = excluded.conflict, \
             ui = COALESCE(excluded.ui, scene_draft_nodes.ui)",
        params![
            row.id,
            row.name,
            row.scene_id,
            row.node_type,
            row.plugin_id,
            row.plugin_version,
            row.config,
            SqlTime(row.create_time),
            SqlTime(row.update_time),
            meta.base_hash,
            meta.removed,
            meta.conflict,
            row.ui
        ],
    )?;
    Ok(())
}

/// As [`put_node`], for an edge.
pub(super) fn put_edge(c: &Connection, row: &EdgeRow, meta: &RowMeta) -> Result<()> {
    c.execute(
        "INSERT INTO scene_draft_edges (id, \"name\", scene_id, source_node_id, target_node_id, mapping, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
         ON CONFLICT (id) DO UPDATE SET \"name\" = excluded.\"name\", \
             source_node_id = excluded.source_node_id, target_node_id = excluded.target_node_id, \
             mapping = excluded.mapping, update_time = excluded.update_time, \
             base_hash = excluded.base_hash, removed = excluded.removed, conflict = excluded.conflict, \
             ui = COALESCE(excluded.ui, scene_draft_edges.ui)",
        params![
            row.id,
            row.name,
            row.scene_id,
            row.source_node_id,
            row.target_node_id,
            row.mapping,
            SqlTime(row.create_time),
            SqlTime(row.update_time),
            meta.base_hash,
            meta.removed,
            meta.conflict,
            row.ui
        ],
    )?;
    Ok(())
}

/// Makes `node_id`'s uploads in `store` exactly `uploads`.
pub(super) fn replace_uploads(
    c: &Connection,
    store: Store,
    node_id: &str,
    uploads: &[NodeUpload],
) -> Result<()> {
    c.execute(
        &format!("DELETE FROM {} WHERE node_id = ?1", store.uploads()),
        [node_id],
    )?;
    let mut insert = c.prepare_cached(&format!(
        "INSERT INTO {} (node_id, \"name\", sha256, \"size\", create_time) VALUES (?1, ?2, ?3, ?4, ?5)",
        store.uploads()
    ))?;
    for u in uploads {
        insert.execute(params![
            node_id,
            u.name,
            u.sha256,
            u.size,
            SqlTime(u.create_time)
        ])?;
    }
    Ok(())
}

/// Every upload of the scene's draft nodes, tombstones included.
pub(super) fn all_uploads(c: &Connection, scene_id: &str) -> Result<Vec<NodeUpload>> {
    all(
        c,
        "SELECT u.* FROM scene_draft_node_uploads u JOIN scene_draft_nodes n ON n.id = u.node_id \
         WHERE n.scene_id = ?1 ORDER BY u.node_id, u.\"name\"",
        [scene_id],
        rows::upload,
    )
}
