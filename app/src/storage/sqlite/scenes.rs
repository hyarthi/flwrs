use crate::modules::node_config::SceneDefaults;
use crate::modules::scene::service::{EdgeRow, ListFilters, NodeRow, NodeUpload, PluginUse, Scene};
use crate::storage::{SceneNameRow, ScenePageRow, Store, TunnelNodeRow};

use super::rows::{self, all};
use super::{EdgeVals, NodeVals, TableNames};
use chrono::Local;
use flwrs_core::sqlite::rusqlite::types::Value;
use flwrs_core::sqlite::rusqlite::{
    Connection, OptionalExtension, Result, params, params_from_iter,
};
use flwrs_core::sqlite::{Json, SqlTime};
use flwrs_types::groups::Group;

// --- uploaded node files ---

pub(super) fn list_uploads(c: &Connection, store: Store, node_id: &str) -> Result<Vec<NodeUpload>> {
    all(
        c,
        &format!(
            "SELECT * FROM {} WHERE node_id = ?1 ORDER BY \"name\"",
            store.uploads()
        ),
        [node_id],
        rows::upload,
    )
}

pub(super) fn list_scene_uploads(
    c: &Connection,
    store: Store,
    scene_id: &str,
) -> Result<Vec<NodeUpload>> {
    all(
        c,
        &format!(
            "SELECT u.* FROM {} u JOIN {} n ON n.id = u.node_id \
             WHERE n.scene_id = ?1{} ORDER BY u.node_id, u.\"name\"",
            store.uploads(),
            store.nodes(),
            store.present("n.")
        ),
        [scene_id],
        rows::upload,
    )
}

pub(super) fn get_upload(
    c: &Connection,
    store: Store,
    node_id: &str,
    name: &str,
) -> Result<NodeUpload> {
    c.prepare_cached(&format!(
        "SELECT * FROM {} WHERE node_id = ?1 AND \"name\" = ?2",
        store.uploads()
    ))?
    .query_row([node_id, name], rows::upload)
}

/// Adds or replaces the node's upload named `name`.
pub(super) fn put_upload(
    c: &Connection,
    store: Store,
    node_id: &str,
    name: &str,
    sha256: &str,
    size: i64,
) -> Result<NodeUpload> {
    c.prepare_cached(&format!(
        "INSERT INTO {} (node_id, \"name\", sha256, \"size\", create_time) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (node_id, \"name\") DO UPDATE SET sha256 = excluded.sha256, \
             \"size\" = excluded.\"size\", create_time = excluded.create_time \
         RETURNING *",
        store.uploads()
    ))?
    .query_row(
        params![node_id, name, sha256, size, SqlTime(Local::now())],
        rows::upload,
    )
}

pub(super) fn delete_upload(
    c: &Connection,
    store: Store,
    node_id: &str,
    name: &str,
) -> Result<u64> {
    let n = c.execute(
        &format!(
            "DELETE FROM {} WHERE node_id = ?1 AND \"name\" = ?2",
            store.uploads()
        ),
        [node_id, name],
    )?;
    Ok(n as u64)
}

/// Every stored file some node still has, live or in a draft (tombstones
/// included: a restore brings their files back): (name, sha256).
pub(super) fn stored_files(c: &Connection) -> Result<Vec<(String, String)>> {
    all(
        c,
        "SELECT \"name\", sha256 FROM scene_node_uploads \
         UNION SELECT \"name\", sha256 FROM scene_draft_node_uploads \
         UNION SELECT \"name\", sha256 FROM scene_draft_history_uploads",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

// --- scenes ---

pub(super) fn get_scene(c: &Connection, id: &str) -> Result<Scene> {
    c.prepare_cached("SELECT * FROM scenes WHERE id = ?1")?
        .query_row([id], rows::scene)
}

pub(super) fn create_scene(
    c: &Connection,
    id: &str,
    name: &str,
    max_hops: Option<u32>,
    defaults: &SceneDefaults,
    groups: &[Group],
) -> Result<Scene> {
    c.prepare_cached(
        "INSERT INTO scenes (id, name, max_hops, defaults, \"groups\") VALUES (?1, ?2, ?3, ?4, ?5) RETURNING *",
    )?
    .query_row(
        params![id, name, max_hops, Json(defaults), Json(groups)],
        rows::scene,
    )
}

pub(super) fn update_scene(
    c: &Connection,
    id: &str,
    name: &str,
    max_hops: Option<u32>,
    defaults: &SceneDefaults,
    groups: &[Group],
) -> Result<Scene> {
    c.prepare_cached(
        "UPDATE scenes SET name = ?1, max_hops = ?2, defaults = ?3, \"groups\" = ?4, update_time = ?5 WHERE id = ?6 RETURNING *",
    )?
    .query_row(
        params![
            name,
            max_hops,
            Json(defaults),
            Json(groups),
            SqlTime(Local::now()),
            id
        ],
        rows::scene,
    )
}

/// Counts a committed change to the scene's live graph.
pub(super) fn bump_revision(c: &Connection, scene_id: &str) -> Result<()> {
    c.execute(
        "UPDATE scenes SET revision = revision + 1 WHERE id = ?1",
        [scene_id],
    )?;
    Ok(())
}

pub(super) fn set_scene_enabled(c: &Connection, id: &str, enabled: bool) -> Result<Scene> {
    c.prepare_cached("UPDATE scenes SET enabled = ?1, update_time = ?2 WHERE id = ?3 RETURNING *")?
        .query_row(params![enabled, SqlTime(Local::now()), id], rows::scene)
}

pub(super) fn delete_scene(c: &Connection, id: &str) -> Result<u64> {
    Ok(c.execute("DELETE FROM scenes WHERE id = ?1", [id])? as u64)
}

/// Every scene, newest first (ids are ULIDs: within a second, too; the live
/// list; no paging).
pub(super) fn all_scenes(c: &Connection) -> Result<Vec<Scene>> {
    all(
        c,
        "SELECT * FROM scenes ORDER BY create_time DESC, id DESC",
        [],
        rows::scene,
    )
}

/// The search's condition on `s` (name, id), numbered from `?1`.
fn search_where(filters: &ListFilters) -> (String, Vec<Value>) {
    let patterns = filters.like_patterns();
    let mut sql = rows::search_cond(&["s.name", "s.id"], patterns.len(), 1);
    let mut values: Vec<Value> = patterns.into_iter().map(Value::Text).collect();
    if let Some(enabled) = filters.enabled {
        values.push(Value::Integer(i64::from(enabled)));
        sql.push_str(&format!(" AND s.enabled = ?{}", values.len()));
    }
    (sql, values)
}

pub(super) fn scene_page(c: &Connection, filters: &ListFilters) -> Result<Vec<ScenePageRow>> {
    let (cond, mut values) = search_where(filters);
    let n = values.len();
    let sql = format!(
        "SELECT s.*, \
             (SELECT COUNT(*) FROM scene_nodes n WHERE n.scene_id = s.id) AS node_count, \
             (SELECT COUNT(*) FROM scene_edges e WHERE e.scene_id = s.id) AS edge_count, \
             c.problems AS check_problems, c.warnings AS check_warnings \
         FROM scenes s LEFT JOIN scene_checks c ON c.scene_id = s.id \
         WHERE {cond} ORDER BY s.create_time DESC, s.id DESC LIMIT ?{} OFFSET ?{}",
        n + 1,
        n + 2
    );
    values.push(Value::Integer(filters.limit));
    values.push(Value::Integer(filters.offset));
    all(c, &sql, params_from_iter(values), |r| {
        Ok(ScenePageRow {
            scene: rows::scene(r)?,
            nodes: r.get("node_count")?,
            edges: r.get("edge_count")?,
            check: super::checks::stored_check(r)?,
        })
    })
}

#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "the cluster page's placements")
)]
pub(super) fn scene_names(c: &Connection, ids: &[String]) -> Result<Vec<SceneNameRow>> {
    let mut out = vec![];
    for chunk in ids.chunks(500) {
        let marks: Vec<String> = (1..=chunk.len()).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "SELECT s.id, s.\"name\", k.mobility, s.defaults FROM scenes s \
             LEFT JOIN scene_checks k ON k.scene_id = s.id WHERE s.id IN ({})",
            marks.join(", ")
        );
        out.extend(all(c, &sql, params_from_iter(chunk), |r| {
            Ok(SceneNameRow {
                id: r.get(0)?,
                name: r.get(1)?,
                mobility: r.get(2)?,
                defaults: r.get(3)?,
            })
        })?);
    }
    Ok(out)
}

pub(super) fn count_scenes(c: &Connection, filters: &ListFilters) -> Result<i64> {
    let (cond, values) = search_where(filters);
    c.prepare_cached(&format!("SELECT COUNT(*) FROM scenes s WHERE {cond}"))?
        .query_row(params_from_iter(values), |r| r.get(0))
}

pub(super) fn set_managed_by(c: &Connection, id: &str, managed_by: Option<&str>) -> Result<()> {
    c.execute(
        "UPDATE scenes SET managed_by = ?1 WHERE id = ?2",
        params![managed_by, id],
    )?;
    Ok(())
}

pub(super) fn managed_scene_id(c: &Connection, managed_by: &str) -> Result<Option<String>> {
    Ok(all(
        c,
        "SELECT id FROM scenes WHERE managed_by = ?1",
        [managed_by],
        |r| r.get(0),
    )?
    .pop())
}

pub(super) fn enabled_scene_ids(c: &Connection) -> Result<Vec<String>> {
    all(
        c,
        "SELECT id FROM scenes WHERE enabled = TRUE ORDER BY create_time, id",
        [],
        |r| r.get(0),
    )
}

// --- nodes ---

pub(super) fn list_nodes(c: &Connection, store: Store, scene_id: &str) -> Result<Vec<NodeRow>> {
    all(
        c,
        &format!(
            "SELECT * FROM {} WHERE scene_id = ?1{} ORDER BY create_time, id",
            store.nodes(),
            store.present("")
        ),
        [scene_id],
        rows::node,
    )
}

pub(super) fn get_node(c: &Connection, store: Store, scene_id: &str, id: &str) -> Result<NodeRow> {
    c.prepare_cached(&format!(
        "SELECT * FROM {} WHERE scene_id = ?1 AND id = ?2{}",
        store.nodes(),
        store.present("")
    ))?
    .query_row([scene_id, id], rows::node)
}

pub(super) fn insert_node(
    c: &Connection,
    store: Store,
    scene_id: &str,
    id: &str,
    v: NodeVals,
) -> Result<NodeRow> {
    c.prepare_cached(&format!(
        "INSERT INTO {} (id, name, scene_id, \"type\", plugin_id, plugin_version, config) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING *",
        store.nodes()
    ))?
    .query_row(
        params![
            id,
            v.name,
            scene_id,
            v.node_type,
            v.plugin_id,
            v.plugin_version,
            v.config
        ],
        rows::node,
    )
}

pub(super) fn update_node(
    c: &Connection,
    store: Store,
    scene_id: &str,
    id: &str,
    v: NodeVals,
) -> Result<NodeRow> {
    c.prepare_cached(&format!(
        "UPDATE {} SET name = ?1, \"type\" = ?2, plugin_id = ?3, plugin_version = ?4, config = ?5, update_time = ?6 \
         WHERE scene_id = ?7 AND id = ?8{} RETURNING *",
        store.nodes(),
        store.present("")
    ))?
    .query_row(
        params![
            v.name,
            v.node_type,
            v.plugin_id,
            v.plugin_version,
            v.config,
            SqlTime(Local::now()),
            scene_id,
            id
        ],
        rows::node,
    )
}

/// A node's layout (`ui`), tombstones included: `None` = no such node.
pub(super) fn get_ui(
    c: &Connection,
    store: Store,
    scene_id: &str,
    id: &str,
) -> Result<Option<Option<String>>> {
    c.prepare_cached(&format!(
        "SELECT ui FROM {} WHERE scene_id = ?1 AND id = ?2",
        store.nodes()
    ))?
    .query_row([scene_id, id], |r| r.get(0))
    .optional()
}

/// Sets a node's layout (`ui`), tombstones included; no update time: layout
/// isn't content. Returns whether the node is there.
pub(super) fn set_ui(
    c: &Connection,
    store: Store,
    scene_id: &str,
    id: &str,
    ui: Option<&str>,
) -> Result<bool> {
    let n = c.execute(
        &format!(
            "UPDATE {} SET ui = ?1 WHERE scene_id = ?2 AND id = ?3",
            store.nodes()
        ),
        params![ui, scene_id, id],
    )?;
    Ok(n > 0)
}

/// As [`set_ui`], for an edge.
pub(super) fn set_edge_ui(
    c: &Connection,
    store: Store,
    scene_id: &str,
    id: &str,
    ui: Option<&str>,
) -> Result<bool> {
    let n = c.execute(
        &format!(
            "UPDATE {} SET ui = ?1 WHERE scene_id = ?2 AND id = ?3",
            store.edges()
        ),
        params![ui, scene_id, id],
    )?;
    Ok(n > 0)
}

/// Deletes the row (a draft's tombstone too: drafts mark removals with
/// `draft::query::remove_node` instead).
pub(super) fn delete_node(c: &Connection, store: Store, scene_id: &str, id: &str) -> Result<u64> {
    let n = c.execute(
        &format!(
            "DELETE FROM {} WHERE scene_id = ?1 AND id = ?2",
            store.nodes()
        ),
        [scene_id, id],
    )?;
    Ok(n as u64)
}

// --- edges ---

pub(super) fn list_edges(c: &Connection, store: Store, scene_id: &str) -> Result<Vec<EdgeRow>> {
    all(
        c,
        &format!(
            "SELECT * FROM {} WHERE scene_id = ?1{} ORDER BY create_time, id",
            store.edges(),
            store.present("")
        ),
        [scene_id],
        rows::edge,
    )
}

pub(super) fn get_edge(c: &Connection, store: Store, scene_id: &str, id: &str) -> Result<EdgeRow> {
    c.prepare_cached(&format!(
        "SELECT * FROM {} WHERE scene_id = ?1 AND id = ?2{}",
        store.edges(),
        store.present("")
    ))?
    .query_row([scene_id, id], rows::edge)
}

pub(super) fn insert_edge(
    c: &Connection,
    store: Store,
    scene_id: &str,
    id: &str,
    v: EdgeVals,
) -> Result<EdgeRow> {
    c.prepare_cached(&format!(
        "INSERT INTO {} (id, name, scene_id, source_node_id, target_node_id, mapping) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING *",
        store.edges()
    ))?
    .query_row(
        params![
            id,
            v.name,
            scene_id,
            v.source_node_id,
            v.target_node_id,
            v.mapping
        ],
        rows::edge,
    )
}

pub(super) fn update_edge(
    c: &Connection,
    store: Store,
    scene_id: &str,
    id: &str,
    v: EdgeVals,
) -> Result<EdgeRow> {
    c.prepare_cached(&format!(
        "UPDATE {} SET name = ?1, source_node_id = ?2, target_node_id = ?3, mapping = ?4, update_time = ?5 \
         WHERE scene_id = ?6 AND id = ?7{} RETURNING *",
        store.edges(),
        store.present("")
    ))?
    .query_row(
        params![
            v.name,
            v.source_node_id,
            v.target_node_id,
            v.mapping,
            SqlTime(Local::now()),
            scene_id,
            id
        ],
        rows::edge,
    )
}

pub(super) fn delete_edge(c: &Connection, store: Store, scene_id: &str, id: &str) -> Result<u64> {
    let n = c.execute(
        &format!(
            "DELETE FROM {} WHERE scene_id = ?1 AND id = ?2",
            store.edges()
        ),
        [scene_id, id],
    )?;
    Ok(n as u64)
}

/// Which nodes use which plugins: live ones, and nodes only in a draft.
pub(super) fn plugin_usage(c: &Connection, plugin_ids: &[String]) -> Result<Vec<PluginUse>> {
    let among = |column: &str| {
        if plugin_ids.is_empty() {
            return "TRUE".to_string();
        }
        let marks: Vec<String> = (1..=plugin_ids.len()).map(|i| format!("?{i}")).collect();
        format!("{column} IN ({})", marks.join(", "))
    };
    let (live, draft) = (among("n.plugin_id"), among("d.plugin_id"));
    all(
        c,
        &format!(
            "SELECT n.plugin_id, n.scene_id, s.\"name\" AS scene_name, n.id AS node_id, n.\"name\" AS node_name, \
                 FALSE AS draft_only \
             FROM scene_nodes n JOIN scenes s ON s.id = n.scene_id WHERE {live} \
             UNION ALL \
             SELECT d.plugin_id, d.scene_id, s.\"name\", d.id, d.\"name\", TRUE \
             FROM scene_draft_nodes d JOIN scenes s ON s.id = d.scene_id \
             WHERE d.removed = FALSE AND NOT EXISTS (SELECT 1 FROM scene_nodes n WHERE n.id = d.id) AND {draft} \
             ORDER BY 3, 2, 5, 4"
        ),
        params_from_iter(plugin_ids),
        rows::plugin_use,
    )
}

pub(super) fn tunnel_nodes(c: &Connection) -> Result<Vec<TunnelNodeRow>> {
    all(
        c,
        "SELECT n.scene_id, s.\"name\" AS scene_name, s.enabled AS scene_enabled, n.id AS node_id, \
             n.\"name\" AS node_name, n.plugin_id, n.config \
         FROM scene_nodes n JOIN scenes s ON s.id = n.scene_id \
         WHERE n.plugin_id IN (?1, ?2) \
         ORDER BY s.\"name\", s.id, n.\"name\", n.id",
        [crate::modules::tunnel::SINK, crate::modules::tunnel::SOURCE],
        rows::tunnel_node,
    )
}
