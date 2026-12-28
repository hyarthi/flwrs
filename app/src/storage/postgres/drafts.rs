//! Queries for drafts' own rows (the graph's rows go through `scenes` with
//! `Store::Draft`).

use crate::modules::node_config::SceneDefaults;
use crate::modules::scene::service::{EdgeRow, NodeRow, NodeUpload, Scene};
use crate::storage::{DraftRow, RowKind, RowMeta, Store};

use super::rows;
use super::{Client, DraftTable, Result, TableNames, all, exec, json_text, one, opt};
use chrono::Local;
use flwrs_core::postgres::JsonParam;
use flwrs_types::groups::Group;

/// Resets a submit's mark (in an `UPDATE scene_drafts SET …`).
const CLEAR_SUBMIT: &str = "submit_state = NULL, submit_problems = NULL, submit_message = NULL, submit_time = NULL, submit_id = NULL";

/// Clears the mark. Returns whether there was one.
pub(super) async fn clear_submit(c: &impl Client, scene_id: &str) -> Result<u64> {
    exec(
        c,
        &format!(
            "UPDATE ~.scene_drafts SET {CLEAR_SUBMIT} WHERE scene_id = $1 AND submit_state IS NOT NULL"
        ),
        &[&scene_id],
    )
    .await
}

pub(super) async fn mark_waiting(c: &impl Client, scene_id: &str, id: &str) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET submit_state = 'WAITING', submit_problems = '[]', \
             submit_message = NULL, submit_time = $1, submit_id = $2 WHERE scene_id = $3",
        &[&Local::now(), &id, &scene_id],
    )
    .await?;
    Ok(())
}

/// The problems of the wait `id`, if it's still the draft's.
pub(super) async fn set_wait_problems(
    c: &impl Client,
    scene_id: &str,
    id: &str,
    problems: &str,
) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET submit_problems = $1 WHERE scene_id = $2 AND submit_id = $3",
        &[&JsonParam(problems), &scene_id, &id],
    )
    .await?;
    Ok(())
}

/// Ends the wait `id` as `FAILED`, if it's still the draft's.
pub(super) async fn mark_failed(
    c: &impl Client,
    scene_id: &str,
    id: &str,
    problems: &str,
    message: Option<&str>,
) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET submit_state = 'FAILED', submit_problems = $1, submit_message = $2, \
             submit_time = $3, submit_id = NULL WHERE scene_id = $4 AND submit_id = $5",
        &[&JsonParam(problems), &message, &Local::now(), &scene_id, &id],
    )
    .await?;
    Ok(())
}

/// Every `WAITING` mark becomes `FAILED` (at start-up).
pub(super) async fn fail_all_waiting(c: &impl Client, message: &str) -> Result<u64> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET submit_state = 'FAILED', submit_message = $1, submit_time = $2, \
             submit_id = NULL WHERE submit_state = 'WAITING'",
        &[&message, &Local::now()],
    )
    .await
}

pub(super) async fn get(c: &impl Client, scene_id: &str) -> Result<Option<DraftRow>> {
    opt(
        c,
        "SELECT * FROM ~.scene_drafts WHERE scene_id = $1",
        &[&scene_id],
        rows::draft,
    )
    .await
}

/// A draft of `scene`'s settings as they are now.
pub(super) async fn insert(c: &impl Client, scene: &Scene, base_hash: &str) -> Result<DraftRow> {
    one(
        c,
        "INSERT INTO ~.scene_drafts (scene_id, base_revision, \"name\", max_hops, defaults, \"groups\", base_hash) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
        &[
            &scene.id,
            &scene.revision,
            &scene.name,
            &scene.max_hops.map(i64::from),
            &json_text(&scene.defaults)?,
            &json_text(&scene.groups)?,
            &base_hash,
        ],
        rows::draft,
    )
    .await
}

/// Marks the draft as changed now (a submit's mark no longer applies).
pub(super) async fn touched(c: &impl Client, scene_id: &str) -> Result<()> {
    exec(
        c,
        &format!("UPDATE ~.scene_drafts SET update_time = $1, {CLEAR_SUBMIT} WHERE scene_id = $2"),
        &[&Local::now(), &scene_id],
    )
    .await?;
    Ok(())
}

pub(super) async fn set_settings(
    c: &impl Client,
    scene_id: &str,
    name: &str,
    max_hops: Option<u32>,
    defaults: &SceneDefaults,
    groups: &[Group],
) -> Result<()> {
    exec(
        c,
        &format!(
            "UPDATE ~.scene_drafts SET \"name\" = $1, max_hops = $2, defaults = $3, \"groups\" = $4, \
                 update_time = $5, {CLEAR_SUBMIT} WHERE scene_id = $6"
        ),
        &[
            &name,
            &max_hops.map(i64::from),
            &json_text(defaults)?,
            &json_text(groups)?,
            &Local::now(),
            &scene_id,
        ],
    )
    .await?;
    Ok(())
}

/// The settings' base and conflict (a rebase or a resolution).
pub(super) async fn set_settings_meta(
    c: &impl Client,
    scene_id: &str,
    base_hash: &str,
    conflict: Option<&str>,
) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET base_hash = $1, conflict = $2 WHERE scene_id = $3",
        &[&base_hash, &conflict, &scene_id],
    )
    .await?;
    Ok(())
}

pub(super) async fn set_base_revision(
    c: &impl Client,
    scene_id: &str,
    revision: i64,
) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET base_revision = $1 WHERE scene_id = $2",
        &[&revision, &scene_id],
    )
    .await?;
    Ok(())
}

/// Deletes the draft (its rows and uploads go by cascade).
pub(super) async fn delete(c: &impl Client, scene_id: &str) -> Result<u64> {
    exec(
        c,
        "DELETE FROM ~.scene_drafts WHERE scene_id = $1",
        &[&scene_id],
    )
    .await
}

// --- nodes and edges, tombstones included ---

pub(super) async fn all_nodes(c: &impl Client, scene_id: &str) -> Result<Vec<(NodeRow, RowMeta)>> {
    all(
        c,
        "SELECT * FROM ~.scene_draft_nodes WHERE scene_id = $1 ORDER BY create_time, id",
        &[&scene_id],
        |r| Ok((rows::node(r)?, rows::row_meta(r)?)),
    )
    .await
}

pub(super) async fn all_edges(c: &impl Client, scene_id: &str) -> Result<Vec<(EdgeRow, RowMeta)>> {
    all(
        c,
        "SELECT * FROM ~.scene_draft_edges WHERE scene_id = $1 ORDER BY create_time, id",
        &[&scene_id],
        |r| Ok((rows::edge(r)?, rows::row_meta(r)?)),
    )
    .await
}

/// A node's or edge's own columns, tombstone or not.
pub(super) async fn meta(
    c: &impl Client,
    kind: RowKind,
    scene_id: &str,
    id: &str,
) -> Result<Option<RowMeta>> {
    let table = kind.table();
    opt(
        c,
        &format!(
            "SELECT id, base_hash, removed, conflict FROM {table} WHERE scene_id = $1 AND id = $2"
        ),
        &[&scene_id, &id],
        rows::row_meta,
    )
    .await
}

pub(super) async fn set_meta(
    c: &impl Client,
    kind: RowKind,
    id: &str,
    meta: &RowMeta,
) -> Result<()> {
    let table = kind.table();
    exec(
        c,
        &format!(
            "UPDATE {table} SET base_hash = $1, removed = $2, conflict = $3, update_time = $4 WHERE id = $5"
        ),
        &[
            &meta.base_hash,
            &meta.removed,
            &meta.conflict,
            &Local::now(),
            &id,
        ],
    )
    .await?;
    Ok(())
}

/// Deletes a node's or edge's row (a node's edges and uploads go with it).
pub(super) async fn delete_row(c: &impl Client, kind: RowKind, id: &str) -> Result<()> {
    let table = kind.table();
    exec(c, &format!("DELETE FROM {table} WHERE id = $1"), &[&id]).await?;
    Ok(())
}

/// Writes a live node's content into the draft (a new row, or over the
/// draft's row with the same id), with its own columns.
pub(super) async fn put_node(c: &impl Client, row: &NodeRow, meta: &RowMeta) -> Result<()> {
    exec(
        c,
        "INSERT INTO ~.scene_draft_nodes (id, \"name\", scene_id, \"type\", plugin_id, plugin_version, config, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) \
         ON CONFLICT (id) DO UPDATE SET \"name\" = excluded.\"name\", \"type\" = excluded.\"type\", \
             plugin_id = excluded.plugin_id, plugin_version = excluded.plugin_version, \
             config = excluded.config, update_time = excluded.update_time, \
             base_hash = excluded.base_hash, removed = excluded.removed, conflict = excluded.conflict, \
             ui = COALESCE(excluded.ui, scene_draft_nodes.ui)",
        &[
            &row.id,
            &row.name,
            &row.scene_id,
            &row.node_type,
            &row.plugin_id,
            &row.plugin_version,
            &JsonParam(&row.config),
            &row.create_time,
            &row.update_time,
            &meta.base_hash,
            &meta.removed,
            &meta.conflict,
            &row.ui.as_deref().map(JsonParam),
        ],
    )
    .await?;
    Ok(())
}

/// As [`put_node`], for an edge.
pub(super) async fn put_edge(c: &impl Client, row: &EdgeRow, meta: &RowMeta) -> Result<()> {
    exec(
        c,
        "INSERT INTO ~.scene_draft_edges (id, \"name\", scene_id, source_node_id, target_node_id, mapping, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
         ON CONFLICT (id) DO UPDATE SET \"name\" = excluded.\"name\", \
             source_node_id = excluded.source_node_id, target_node_id = excluded.target_node_id, \
             mapping = excluded.mapping, update_time = excluded.update_time, \
             base_hash = excluded.base_hash, removed = excluded.removed, conflict = excluded.conflict, \
             ui = COALESCE(excluded.ui, scene_draft_edges.ui)",
        &[
            &row.id,
            &row.name,
            &row.scene_id,
            &row.source_node_id,
            &row.target_node_id,
            &row.mapping.as_deref().map(JsonParam),
            &row.create_time,
            &row.update_time,
            &meta.base_hash,
            &meta.removed,
            &meta.conflict,
            &row.ui.as_deref().map(JsonParam),
        ],
    )
    .await?;
    Ok(())
}

/// Makes `node_id`'s uploads in `store` exactly `uploads`.
pub(super) async fn replace_uploads(
    c: &impl Client,
    store: Store,
    node_id: &str,
    uploads: &[NodeUpload],
) -> Result<()> {
    exec(
        c,
        &format!("DELETE FROM {} WHERE node_id = $1", store.uploads()),
        &[&node_id],
    )
    .await?;
    let insert = format!(
        "INSERT INTO {} (node_id, \"name\", sha256, \"size\", create_time) VALUES ($1, $2, $3, $4, $5)",
        store.uploads()
    );
    for u in uploads {
        exec(
            c,
            &insert,
            &[&node_id, &u.name, &u.sha256, &u.size, &u.create_time],
        )
        .await?;
    }
    Ok(())
}

/// Every upload of the scene's draft nodes, tombstones included.
pub(super) async fn all_uploads(c: &impl Client, scene_id: &str) -> Result<Vec<NodeUpload>> {
    all(
        c,
        "SELECT u.* FROM ~.scene_draft_node_uploads u JOIN ~.scene_draft_nodes n ON n.id = u.node_id \
         WHERE n.scene_id = $1 ORDER BY u.node_id, u.\"name\"",
        &[&scene_id],
        rows::upload,
    )
    .await
}
