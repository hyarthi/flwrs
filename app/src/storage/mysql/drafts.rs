//! Queries for drafts' own rows (the graph's rows go through `scenes` with
//! `Store::Draft`).

use crate::modules::node_config::SceneDefaults;
use crate::modules::scene::service::{EdgeRow, NodeRow, NodeUpload, Scene};
use crate::storage::{DraftRow, RowKind, RowMeta, Store};

use super::rows;
use super::{DraftTable, Result, TableNames, all, exec, json_text, now, opt, time, v};
use flwrs_core::mysql::Conn;
use flwrs_core::store::StoreError;
use flwrs_types::groups::Group;

/// Resets a submit's mark (in an `UPDATE scene_drafts SET …`).
const CLEAR_SUBMIT: &str = "submit_state = NULL, submit_problems = NULL, submit_message = NULL, submit_time = NULL, submit_id = NULL";

/// Clears the mark. Returns whether there was one.
pub(super) async fn clear_submit(c: &mut Conn, scene_id: &str) -> Result<u64> {
    exec(
        c,
        &format!(
            "UPDATE ~.scene_drafts SET {CLEAR_SUBMIT} WHERE scene_id = ? AND submit_state IS NOT NULL"
        ),
        vec![v(scene_id)],
    )
    .await
}

pub(super) async fn mark_waiting(c: &mut Conn, scene_id: &str, id: &str) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET submit_state = 'WAITING', submit_problems = '[]', \
             submit_message = NULL, submit_time = ?, submit_id = ? WHERE scene_id = ?",
        vec![now(), v(id), v(scene_id)],
    )
    .await?;
    Ok(())
}

/// The problems of the wait `id`, if it's still the draft's.
pub(super) async fn set_wait_problems(
    c: &mut Conn,
    scene_id: &str,
    id: &str,
    problems: &str,
) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET submit_problems = ? WHERE scene_id = ? AND submit_id = ?",
        vec![v(problems), v(scene_id), v(id)],
    )
    .await?;
    Ok(())
}

/// Ends the wait `id` as `FAILED`, if it's still the draft's.
pub(super) async fn mark_failed(
    c: &mut Conn,
    scene_id: &str,
    id: &str,
    problems: &str,
    message: Option<&str>,
) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET submit_state = 'FAILED', submit_problems = ?, submit_message = ?, \
             submit_time = ?, submit_id = NULL WHERE scene_id = ? AND submit_id = ?",
        vec![v(problems), v(message), now(), v(scene_id), v(id)],
    )
    .await?;
    Ok(())
}

/// Every `WAITING` mark becomes `FAILED` (at start-up).
pub(super) async fn fail_all_waiting(c: &mut Conn, message: &str) -> Result<u64> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET submit_state = 'FAILED', submit_message = ?, submit_time = ?, \
             submit_id = NULL WHERE submit_state = 'WAITING'",
        vec![v(message), now()],
    )
    .await
}

pub(super) async fn get(c: &mut Conn, scene_id: &str) -> Result<Option<DraftRow>> {
    opt(
        c,
        "SELECT * FROM ~.scene_drafts WHERE scene_id = ?",
        vec![v(scene_id)],
        rows::draft,
    )
    .await
}

/// A draft of `scene`'s settings as they are now.
pub(super) async fn insert(c: &mut Conn, scene: &Scene, base_hash: &str) -> Result<DraftRow> {
    let t = now();
    exec(
        c,
        "INSERT INTO ~.scene_drafts (scene_id, base_revision, \"name\", max_hops, defaults, \"groups\", \
             base_hash, create_time, update_time) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            v(scene.id.as_str()),
            v(scene.revision),
            v(scene.name.as_str()),
            v(scene.max_hops.map(i64::from)),
            v(json_text(&scene.defaults)?),
            v(json_text(&scene.groups)?),
            v(base_hash),
            t.clone(),
            t,
        ],
    )
    .await?;
    get(c, &scene.id).await?.ok_or(StoreError::NotFound)
}

/// Marks the draft as changed now (a submit's mark no longer applies).
pub(super) async fn touched(c: &mut Conn, scene_id: &str) -> Result<()> {
    exec(
        c,
        &format!("UPDATE ~.scene_drafts SET update_time = ?, {CLEAR_SUBMIT} WHERE scene_id = ?"),
        vec![now(), v(scene_id)],
    )
    .await?;
    Ok(())
}

pub(super) async fn set_settings(
    c: &mut Conn,
    scene_id: &str,
    name: &str,
    max_hops: Option<u32>,
    defaults: &SceneDefaults,
    groups: &[Group],
) -> Result<()> {
    exec(
        c,
        &format!(
            "UPDATE ~.scene_drafts SET \"name\" = ?, max_hops = ?, defaults = ?, \"groups\" = ?, \
                 update_time = ?, {CLEAR_SUBMIT} WHERE scene_id = ?"
        ),
        vec![
            v(name),
            v(max_hops.map(i64::from)),
            v(json_text(defaults)?),
            v(json_text(groups)?),
            now(),
            v(scene_id),
        ],
    )
    .await?;
    Ok(())
}

/// The settings' base and conflict (a rebase or a resolution).
pub(super) async fn set_settings_meta(
    c: &mut Conn,
    scene_id: &str,
    base_hash: &str,
    conflict: Option<&str>,
) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET base_hash = ?, conflict = ? WHERE scene_id = ?",
        vec![v(base_hash), v(conflict), v(scene_id)],
    )
    .await?;
    Ok(())
}

pub(super) async fn set_base_revision(c: &mut Conn, scene_id: &str, revision: i64) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET base_revision = ? WHERE scene_id = ?",
        vec![v(revision), v(scene_id)],
    )
    .await?;
    Ok(())
}

/// Deletes the draft (its rows and uploads go by cascade).
pub(super) async fn delete(c: &mut Conn, scene_id: &str) -> Result<u64> {
    exec(
        c,
        "DELETE FROM ~.scene_drafts WHERE scene_id = ?",
        vec![v(scene_id)],
    )
    .await
}

// --- nodes and edges, tombstones included ---

pub(super) async fn all_nodes(c: &mut Conn, scene_id: &str) -> Result<Vec<(NodeRow, RowMeta)>> {
    all(
        c,
        "SELECT * FROM ~.scene_draft_nodes WHERE scene_id = ? ORDER BY create_time, id",
        vec![v(scene_id)],
        |r| Ok((rows::node(r)?, rows::row_meta(r)?)),
    )
    .await
}

pub(super) async fn all_edges(c: &mut Conn, scene_id: &str) -> Result<Vec<(EdgeRow, RowMeta)>> {
    all(
        c,
        "SELECT * FROM ~.scene_draft_edges WHERE scene_id = ? ORDER BY create_time, id",
        vec![v(scene_id)],
        |r| Ok((rows::edge(r)?, rows::row_meta(r)?)),
    )
    .await
}

/// A node's or edge's own columns, tombstone or not.
pub(super) async fn meta(
    c: &mut Conn,
    kind: RowKind,
    scene_id: &str,
    id: &str,
) -> Result<Option<RowMeta>> {
    let table = kind.table();
    opt(
        c,
        &format!(
            "SELECT id, base_hash, removed, conflict FROM {table} WHERE scene_id = ? AND id = ?"
        ),
        vec![v(scene_id), v(id)],
        rows::row_meta,
    )
    .await
}

pub(super) async fn set_meta(c: &mut Conn, kind: RowKind, id: &str, meta: &RowMeta) -> Result<()> {
    let table = kind.table();
    exec(
        c,
        &format!(
            "UPDATE {table} SET base_hash = ?, removed = ?, conflict = ?, update_time = ? WHERE id = ?"
        ),
        vec![
            v(meta.base_hash.as_deref()),
            v(meta.removed),
            v(meta.conflict.as_deref()),
            now(),
            v(id),
        ],
    )
    .await?;
    Ok(())
}

/// Deletes a node's or edge's row (a node's edges and uploads go with it).
pub(super) async fn delete_row(c: &mut Conn, kind: RowKind, id: &str) -> Result<()> {
    let table = kind.table();
    exec(c, &format!("DELETE FROM {table} WHERE id = ?"), vec![v(id)]).await?;
    Ok(())
}

/// Writes a live node's content into the draft (a new row, or over the
/// draft's row with the same id), with its own columns.
pub(super) async fn put_node(c: &mut Conn, row: &NodeRow, meta: &RowMeta) -> Result<()> {
    exec(
        c,
        "INSERT INTO ~.scene_draft_nodes (id, \"name\", scene_id, \"type\", plugin_id, plugin_version, config, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON DUPLICATE KEY UPDATE \"name\" = VALUES(\"name\"), \"type\" = VALUES(\"type\"), \
             plugin_id = VALUES(plugin_id), plugin_version = VALUES(plugin_version), \
             config = VALUES(config), update_time = VALUES(update_time), \
             base_hash = VALUES(base_hash), removed = VALUES(removed), conflict = VALUES(conflict), \
             ui = COALESCE(VALUES(ui), ui)",
        vec![
            v(row.id.as_str()),
            v(row.name.as_deref()),
            v(row.scene_id.as_str()),
            v(row.node_type.as_str()),
            v(row.plugin_id.as_str()),
            v(row.plugin_version.as_deref()),
            v(row.config.as_str()),
            time(&row.create_time),
            time(&row.update_time),
            v(meta.base_hash.as_deref()),
            v(meta.removed),
            v(meta.conflict.as_deref()),
            v(row.ui.as_deref()),
        ],
    )
    .await?;
    Ok(())
}

/// As [`put_node`], for an edge.
pub(super) async fn put_edge(c: &mut Conn, row: &EdgeRow, meta: &RowMeta) -> Result<()> {
    exec(
        c,
        "INSERT INTO ~.scene_draft_edges (id, \"name\", scene_id, source_node_id, target_node_id, mapping, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON DUPLICATE KEY UPDATE \"name\" = VALUES(\"name\"), \
             source_node_id = VALUES(source_node_id), target_node_id = VALUES(target_node_id), \
             mapping = VALUES(mapping), update_time = VALUES(update_time), \
             base_hash = VALUES(base_hash), removed = VALUES(removed), conflict = VALUES(conflict), \
             ui = COALESCE(VALUES(ui), ui)",
        vec![
            v(row.id.as_str()),
            v(row.name.as_deref()),
            v(row.scene_id.as_str()),
            v(row.source_node_id.as_str()),
            v(row.target_node_id.as_str()),
            v(row.mapping.as_deref()),
            time(&row.create_time),
            time(&row.update_time),
            v(meta.base_hash.as_deref()),
            v(meta.removed),
            v(meta.conflict.as_deref()),
            v(row.ui.as_deref()),
        ],
    )
    .await?;
    Ok(())
}

/// Makes `node_id`'s uploads in `store` exactly `uploads`.
pub(super) async fn replace_uploads(
    c: &mut Conn,
    store: Store,
    node_id: &str,
    uploads: &[NodeUpload],
) -> Result<()> {
    exec(
        c,
        &format!("DELETE FROM {} WHERE node_id = ?", store.uploads()),
        vec![v(node_id)],
    )
    .await?;
    let insert = format!(
        "INSERT INTO {} (node_id, \"name\", sha256, \"size\", create_time) VALUES (?, ?, ?, ?, ?)",
        store.uploads()
    );
    for u in uploads {
        exec(
            c,
            &insert,
            vec![
                v(node_id),
                v(u.name.as_str()),
                v(u.sha256.as_str()),
                v(u.size),
                time(&u.create_time),
            ],
        )
        .await?;
    }
    Ok(())
}

/// Every upload of the scene's draft nodes, tombstones included.
pub(super) async fn all_uploads(c: &mut Conn, scene_id: &str) -> Result<Vec<NodeUpload>> {
    all(
        c,
        "SELECT u.* FROM ~.scene_draft_node_uploads u JOIN ~.scene_draft_nodes n ON n.id = u.node_id \
         WHERE n.scene_id = ? ORDER BY u.node_id, u.\"name\"",
        vec![v(scene_id)],
        rows::upload,
    )
    .await
}
