use crate::modules::node_config::SceneDefaults;
use crate::modules::scene::service::{EdgeRow, ListFilters, NodeRow, NodeUpload, PluginUse, Scene};
use crate::storage::{EdgeValues, NodeValues, SceneNameRow, ScenePageRow, Store, TunnelNodeRow};

use super::rows;
use super::{Client, Result, TableNames, all, exec, json_text, one, opt};
use chrono::Local;
use flwrs_core::postgres::JsonParam;
use flwrs_core::postgres::tokio_postgres::types::ToSql;
use flwrs_types::groups::Group;

// --- uploaded node files ---

pub(super) async fn list_uploads(
    c: &impl Client,
    store: Store,
    node_id: &str,
) -> Result<Vec<NodeUpload>> {
    all(
        c,
        &format!(
            "SELECT * FROM {} WHERE node_id = $1 ORDER BY \"name\"",
            store.uploads()
        ),
        &[&node_id],
        rows::upload,
    )
    .await
}

pub(super) async fn list_scene_uploads(
    c: &impl Client,
    store: Store,
    scene_id: &str,
) -> Result<Vec<NodeUpload>> {
    all(
        c,
        &format!(
            "SELECT u.* FROM {} u JOIN {} n ON n.id = u.node_id \
             WHERE n.scene_id = $1{} ORDER BY u.node_id, u.\"name\"",
            store.uploads(),
            store.nodes(),
            store.present("n.")
        ),
        &[&scene_id],
        rows::upload,
    )
    .await
}

pub(super) async fn get_upload(
    c: &impl Client,
    store: Store,
    node_id: &str,
    name: &str,
) -> Result<NodeUpload> {
    one(
        c,
        &format!(
            "SELECT * FROM {} WHERE node_id = $1 AND \"name\" = $2",
            store.uploads()
        ),
        &[&node_id, &name],
        rows::upload,
    )
    .await
}

/// Adds or replaces the node's upload named `name`.
pub(super) async fn put_upload(
    c: &impl Client,
    store: Store,
    node_id: &str,
    name: &str,
    sha256: &str,
    size: i64,
) -> Result<NodeUpload> {
    one(
        c,
        &format!(
            "INSERT INTO {} (node_id, \"name\", sha256, \"size\", create_time) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (node_id, \"name\") DO UPDATE SET sha256 = excluded.sha256, \
                 \"size\" = excluded.\"size\", create_time = excluded.create_time \
             RETURNING *",
            store.uploads()
        ),
        &[&node_id, &name, &sha256, &size, &Local::now()],
        rows::upload,
    )
    .await
}

pub(super) async fn delete_upload(
    c: &impl Client,
    store: Store,
    node_id: &str,
    name: &str,
) -> Result<u64> {
    exec(
        c,
        &format!(
            "DELETE FROM {} WHERE node_id = $1 AND \"name\" = $2",
            store.uploads()
        ),
        &[&node_id, &name],
    )
    .await
}

/// Every stored file some node still has, live or in a draft (tombstones
/// included: a restore brings their files back): (name, sha256).
pub(super) async fn stored_files(c: &impl Client) -> Result<Vec<(String, String)>> {
    all(
        c,
        "SELECT \"name\", sha256 FROM ~.scene_node_uploads \
         UNION SELECT \"name\", sha256 FROM ~.scene_draft_node_uploads \
         UNION SELECT \"name\", sha256 FROM ~.scene_draft_history_uploads",
        &[],
        |r| Ok((r.try_get(0)?, r.try_get(1)?)),
    )
    .await
}

// --- scenes ---

pub(super) async fn get_scene(c: &impl Client, id: &str) -> Result<Scene> {
    one(
        c,
        "SELECT * FROM ~.scenes WHERE id = $1",
        &[&id],
        rows::scene,
    )
    .await
}

pub(super) async fn create_scene(
    c: &impl Client,
    id: &str,
    name: &str,
    max_hops: Option<u32>,
    defaults: &SceneDefaults,
    groups: &[Group],
) -> Result<Scene> {
    one(
        c,
        "INSERT INTO ~.scenes (id, \"name\", max_hops, defaults, \"groups\") VALUES ($1, $2, $3, $4, $5) RETURNING *",
        &[
            &id,
            &name,
            &max_hops.map(i64::from),
            &json_text(defaults)?,
            &json_text(groups)?,
        ],
        rows::scene,
    )
    .await
}

pub(super) async fn update_scene(
    c: &impl Client,
    id: &str,
    name: &str,
    max_hops: Option<u32>,
    defaults: &SceneDefaults,
    groups: &[Group],
) -> Result<Scene> {
    one(
        c,
        "UPDATE ~.scenes SET \"name\" = $1, max_hops = $2, defaults = $3, \"groups\" = $4, update_time = $5 \
         WHERE id = $6 RETURNING *",
        &[
            &name,
            &max_hops.map(i64::from),
            &json_text(defaults)?,
            &json_text(groups)?,
            &Local::now(),
            &id,
        ],
        rows::scene,
    )
    .await
}

/// Counts a committed change to the scene's live graph.
pub(super) async fn bump_revision(c: &impl Client, scene_id: &str) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scenes SET revision = revision + 1 WHERE id = $1",
        &[&scene_id],
    )
    .await?;
    Ok(())
}

pub(super) async fn set_scene_enabled(c: &impl Client, id: &str, enabled: bool) -> Result<Scene> {
    one(
        c,
        "UPDATE ~.scenes SET enabled = $1, update_time = $2 WHERE id = $3 RETURNING *",
        &[&enabled, &Local::now(), &id],
        rows::scene,
    )
    .await
}

pub(super) async fn delete_scene(c: &impl Client, id: &str) -> Result<u64> {
    exec(c, "DELETE FROM ~.scenes WHERE id = $1", &[&id]).await
}

/// Every scene, newest first.
pub(super) async fn all_scenes(c: &impl Client) -> Result<Vec<Scene>> {
    all(
        c,
        "SELECT * FROM ~.scenes ORDER BY create_time DESC, id DESC",
        &[],
        rows::scene,
    )
    .await
}

/// The search's condition on `s` (name, id), numbered from `$1`; `enabled`
/// (if any) the parameter after the patterns.
fn search_where(patterns: &[String], enabled: Option<bool>) -> String {
    let mut sql = super::search_cond(&["s.\"name\"", "s.id"], patterns.len(), 1);
    if enabled.is_some() {
        sql.push_str(&format!(" AND s.enabled = ${}", patterns.len() + 1));
    }
    sql
}

pub(super) async fn scene_page(
    c: &impl Client,
    filters: &ListFilters,
) -> Result<Vec<ScenePageRow>> {
    let patterns = filters.like_patterns();
    let n = patterns.len() + usize::from(filters.enabled.is_some());
    let sql = format!(
        "SELECT s.*, \
             (SELECT COUNT(*) FROM ~.scene_nodes n WHERE n.scene_id = s.id) AS node_count, \
             (SELECT COUNT(*) FROM ~.scene_edges e WHERE e.scene_id = s.id) AS edge_count, \
             c.problems AS check_problems, c.warnings AS check_warnings \
         FROM ~.scenes s LEFT JOIN ~.scene_checks c ON c.scene_id = s.id \
         WHERE {} ORDER BY s.create_time DESC, s.id DESC LIMIT ${} OFFSET ${}",
        search_where(&patterns, filters.enabled),
        n + 1,
        n + 2
    );
    let mut params: Vec<&(dyn ToSql + Sync)> = patterns.iter().map(|p| p as _).collect();
    if let Some(enabled) = &filters.enabled {
        params.push(enabled);
    }
    params.push(&filters.limit);
    params.push(&filters.offset);
    all(c, &sql, &params, |r| {
        Ok(ScenePageRow {
            scene: rows::scene(r)?,
            nodes: r.try_get("node_count")?,
            edges: r.try_get("edge_count")?,
            check: super::checks::stored_check(r)?,
        })
    })
    .await
}

pub(super) async fn scene_names(c: &impl Client, ids: &[String]) -> Result<Vec<SceneNameRow>> {
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    all(
        c,
        "SELECT s.id, s.\"name\", k.mobility, s.defaults FROM ~.scenes s \
         LEFT JOIN ~.scene_checks k ON k.scene_id = s.id WHERE s.id = ANY($1)",
        &[&ids],
        |r| {
            Ok(SceneNameRow {
                id: r.try_get(0)?,
                name: r.try_get(1)?,
                mobility: rows::json_opt(r, "mobility")?,
                defaults: rows::json_str(r, "defaults")?,
            })
        },
    )
    .await
}

pub(super) async fn count_scenes(c: &impl Client, filters: &ListFilters) -> Result<i64> {
    let patterns = filters.like_patterns();
    let sql = format!(
        "SELECT COUNT(*) FROM ~.scenes s WHERE {}",
        search_where(&patterns, filters.enabled)
    );
    let mut params: Vec<&(dyn ToSql + Sync)> = patterns.iter().map(|p| p as _).collect();
    if let Some(enabled) = &filters.enabled {
        params.push(enabled);
    }
    one(c, &sql, &params, |r| Ok(r.try_get(0)?)).await
}

pub(super) async fn set_managed_by(
    c: &impl Client,
    id: &str,
    managed_by: Option<&str>,
) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scenes SET managed_by = $1 WHERE id = $2",
        &[&managed_by, &id],
    )
    .await?;
    Ok(())
}

pub(super) async fn managed_scene_id(c: &impl Client, managed_by: &str) -> Result<Option<String>> {
    let ids: Vec<String> = all(
        c,
        "SELECT id FROM ~.scenes WHERE managed_by = $1",
        &[&managed_by],
        |r| Ok(r.try_get(0)?),
    )
    .await?;
    Ok(ids.into_iter().next())
}

pub(super) async fn enabled_scene_ids(c: &impl Client) -> Result<Vec<String>> {
    all(
        c,
        "SELECT id FROM ~.scenes WHERE enabled = TRUE ORDER BY create_time, id",
        &[],
        |r| Ok(r.try_get(0)?),
    )
    .await
}

// --- nodes ---

pub(super) async fn list_nodes(
    c: &impl Client,
    store: Store,
    scene_id: &str,
) -> Result<Vec<NodeRow>> {
    all(
        c,
        &format!(
            "SELECT * FROM {} WHERE scene_id = $1{} ORDER BY create_time, id",
            store.nodes(),
            store.present("")
        ),
        &[&scene_id],
        rows::node,
    )
    .await
}

pub(super) async fn get_node(
    c: &impl Client,
    store: Store,
    scene_id: &str,
    id: &str,
) -> Result<NodeRow> {
    one(
        c,
        &format!(
            "SELECT * FROM {} WHERE scene_id = $1 AND id = $2{}",
            store.nodes(),
            store.present("")
        ),
        &[&scene_id, &id],
        rows::node,
    )
    .await
}

pub(super) async fn insert_node(
    c: &impl Client,
    store: Store,
    scene_id: &str,
    id: &str,
    v: &NodeValues<'_>,
) -> Result<NodeRow> {
    one(
        c,
        &format!(
            "INSERT INTO {} (id, \"name\", scene_id, \"type\", plugin_id, plugin_version, config) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
            store.nodes()
        ),
        &[
            &id,
            &v.name,
            &scene_id,
            &v.node_type,
            &v.plugin_id,
            &v.plugin_version,
            &JsonParam(v.config),
        ],
        rows::node,
    )
    .await
}

pub(super) async fn update_node(
    c: &impl Client,
    store: Store,
    scene_id: &str,
    id: &str,
    v: &NodeValues<'_>,
) -> Result<NodeRow> {
    one(
        c,
        &format!(
            "UPDATE {} SET \"name\" = $1, \"type\" = $2, plugin_id = $3, plugin_version = $4, config = $5, \
                 update_time = $6 \
             WHERE scene_id = $7 AND id = $8{} RETURNING *",
            store.nodes(),
            store.present("")
        ),
        &[
            &v.name,
            &v.node_type,
            &v.plugin_id,
            &v.plugin_version,
            &JsonParam(v.config),
            &Local::now(),
            &scene_id,
            &id,
        ],
        rows::node,
    )
    .await
}

/// A node's layout (`ui`), tombstones included: `None` = no such node.
pub(super) async fn get_ui(
    c: &impl Client,
    store: Store,
    scene_id: &str,
    id: &str,
) -> Result<Option<Option<String>>> {
    opt(
        c,
        &format!(
            "SELECT ui FROM {} WHERE scene_id = $1 AND id = $2",
            store.nodes()
        ),
        &[&scene_id, &id],
        |r| rows::json_opt(r, "ui"),
    )
    .await
}

/// Sets a node's layout (`ui`), tombstones included; no update time: layout
/// isn't content. Returns whether the node is there.
pub(super) async fn set_ui(
    c: &impl Client,
    store: Store,
    scene_id: &str,
    id: &str,
    ui: Option<&str>,
) -> Result<bool> {
    let n = exec(
        c,
        &format!(
            "UPDATE {} SET ui = $1 WHERE scene_id = $2 AND id = $3",
            store.nodes()
        ),
        &[&ui.map(JsonParam), &scene_id, &id],
    )
    .await?;
    Ok(n > 0)
}

/// As [`set_ui`], for an edge.
pub(super) async fn set_edge_ui(
    c: &impl Client,
    store: Store,
    scene_id: &str,
    id: &str,
    ui: Option<&str>,
) -> Result<bool> {
    let n = exec(
        c,
        &format!(
            "UPDATE {} SET ui = $1 WHERE scene_id = $2 AND id = $3",
            store.edges()
        ),
        &[&ui.map(JsonParam), &scene_id, &id],
    )
    .await?;
    Ok(n > 0)
}

/// Deletes the row (a draft's tombstone too).
pub(super) async fn delete_node(
    c: &impl Client,
    store: Store,
    scene_id: &str,
    id: &str,
) -> Result<u64> {
    exec(
        c,
        &format!(
            "DELETE FROM {} WHERE scene_id = $1 AND id = $2",
            store.nodes()
        ),
        &[&scene_id, &id],
    )
    .await
}

// --- edges ---

pub(super) async fn list_edges(
    c: &impl Client,
    store: Store,
    scene_id: &str,
) -> Result<Vec<EdgeRow>> {
    all(
        c,
        &format!(
            "SELECT * FROM {} WHERE scene_id = $1{} ORDER BY create_time, id",
            store.edges(),
            store.present("")
        ),
        &[&scene_id],
        rows::edge,
    )
    .await
}

pub(super) async fn get_edge(
    c: &impl Client,
    store: Store,
    scene_id: &str,
    id: &str,
) -> Result<EdgeRow> {
    one(
        c,
        &format!(
            "SELECT * FROM {} WHERE scene_id = $1 AND id = $2{}",
            store.edges(),
            store.present("")
        ),
        &[&scene_id, &id],
        rows::edge,
    )
    .await
}

pub(super) async fn insert_edge(
    c: &impl Client,
    store: Store,
    scene_id: &str,
    id: &str,
    v: &EdgeValues<'_>,
) -> Result<EdgeRow> {
    one(
        c,
        &format!(
            "INSERT INTO {} (id, \"name\", scene_id, source_node_id, target_node_id, mapping) \
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING *",
            store.edges()
        ),
        &[
            &id,
            &v.name,
            &scene_id,
            &v.source_node_id,
            &v.target_node_id,
            &v.mapping.map(JsonParam),
        ],
        rows::edge,
    )
    .await
}

pub(super) async fn update_edge(
    c: &impl Client,
    store: Store,
    scene_id: &str,
    id: &str,
    v: &EdgeValues<'_>,
) -> Result<EdgeRow> {
    one(
        c,
        &format!(
            "UPDATE {} SET \"name\" = $1, source_node_id = $2, target_node_id = $3, mapping = $4, \
                 update_time = $5 \
             WHERE scene_id = $6 AND id = $7{} RETURNING *",
            store.edges(),
            store.present("")
        ),
        &[
            &v.name,
            &v.source_node_id,
            &v.target_node_id,
            &v.mapping.map(JsonParam),
            &Local::now(),
            &scene_id,
            &id,
        ],
        rows::edge,
    )
    .await
}

pub(super) async fn delete_edge(
    c: &impl Client,
    store: Store,
    scene_id: &str,
    id: &str,
) -> Result<u64> {
    exec(
        c,
        &format!(
            "DELETE FROM {} WHERE scene_id = $1 AND id = $2",
            store.edges()
        ),
        &[&scene_id, &id],
    )
    .await
}

/// Which nodes use which plugins: live ones, and nodes only in a draft.
pub(super) async fn plugin_usage(c: &impl Client, plugin_ids: &[String]) -> Result<Vec<PluginUse>> {
    let ids: Vec<&str> = plugin_ids.iter().map(String::as_str).collect();
    let all_of = ids.is_empty();
    let (live, draft) = (
        "($2 OR n.plugin_id = ANY($1))",
        "($2 OR d.plugin_id = ANY($1))",
    );
    all(
        c,
        &format!(
            "SELECT n.plugin_id, n.scene_id, s.\"name\" AS scene_name, n.id AS node_id, n.\"name\" AS node_name, \
                 FALSE AS draft_only \
             FROM ~.scene_nodes n JOIN ~.scenes s ON s.id = n.scene_id WHERE {live} \
             UNION ALL \
             SELECT d.plugin_id, d.scene_id, s.\"name\", d.id, d.\"name\", TRUE \
             FROM ~.scene_draft_nodes d JOIN ~.scenes s ON s.id = d.scene_id \
             WHERE d.removed = FALSE AND NOT EXISTS (SELECT 1 FROM ~.scene_nodes n WHERE n.id = d.id) AND {draft} \
             ORDER BY 3, 2, 5 NULLS FIRST, 4"
        ),
        &[&ids, &all_of],
        rows::plugin_use,
    )
    .await
}

pub(super) async fn tunnel_nodes(c: &impl Client) -> Result<Vec<TunnelNodeRow>> {
    all(
        c,
        "SELECT n.scene_id, s.\"name\" AS scene_name, s.enabled AS scene_enabled, n.id AS node_id, \
             n.\"name\" AS node_name, n.plugin_id, n.config \
         FROM ~.scene_nodes n JOIN ~.scenes s ON s.id = n.scene_id \
         WHERE n.plugin_id IN ($1, $2) \
         ORDER BY s.\"name\", s.id, n.\"name\" NULLS FIRST, n.id",
        &[
            &crate::modules::tunnel::SINK,
            &crate::modules::tunnel::SOURCE,
        ],
        rows::tunnel_node,
    )
    .await
}
